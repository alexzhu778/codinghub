//! 1:1 port of `scripts/seat-env.mjs` (Stage 185 T832 M2 block 3).
//!
//! JS → Rust mapping (every JS export):
//!
//! | JS (`seat-env.mjs`) | Rust (`seat_env`) |
//! |---|---|
//! | `ENGINE_CONFIG_DIR_ENV` | [`ENGINE_CONFIG_DIR_ENV`] + [`engine_config_dir_env`] |
//! | `resolveSeatAccountHome` | [`resolve_seat_account_home`] |
//! | `foregroundIsSeatEngine` | [`foreground_is_seat_engine`] |
//! | `probeLiveSeatEnv` | [`probe_live_seat_env`] |
//! | `syncProjectSeatEnv` | [`sync_project_seat_env`] |
//! | `syncAllActiveProjectsSeatEnv` | [`sync_all_active_projects_seat_env`] |
//! | `findPersistedSeatEnv` | [`find_persisted_seat_env`] (+ source helpers) |
//!
//! Internal JS helpers ported: `cleanText` ([`clean_text`]),
//! `normalizeDirPath`, `isHostNativeEngineDir`,
//! `ENGINE_NATIVE_DIR_REL`, `readLiveProcHome`, `probeLiveProcEnvVar`
//! ([`probe_live_proc_env_var`]), `resolveNonNativeAccountDir`,
//! `foregroundTokens`, `procValueIsNativeOrUnset`,
//! `resolveInstanceDir` ([`resolve_instance_dir`]), `invokeLabelSetter`/
//! `setSeatLabel` ([`LabelSetResult`] + [`SetLabelFn`]),
//! `readRosterForSync`, `seatEnvSource` ([`PersistedSeatEnvSource`]).
//!
//! `getEngineSpec` (JS `engines.mjs`) is realized here over the bundled
//! `engines.json` catalog shipped with `codinghub-engines`
//! ([`load_engine_specs`]); revive reuses the same loader. Real
//! `/proc/<pid>/environ` reads happen only under an explicit proc root
//! (fake trees in tests); an injected reader mirrors JS
//! `opts.readProcEnvVar`. Terminal observations/labels come through
//! the injectable closures in [`SyncOptions`] (`hcGet`/`setLabel`
//! seams), falling back to [`TerminalIo::list_terminals`].

use codinghub_project::roster::{self, Roster, RosterMember, SeatEnv};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::traits::{self, TerminalIo};
use crate::watchdog::TerminalObservation;

/// JS `DEFAULT_PROC_ROOT`.
pub const DEFAULT_PROC_ROOT: &str = "/proc";

/// JS `ENGINE_CONFIG_DIR_ENV` (frozen): engine -> config-dir env var.
pub const ENGINE_CONFIG_DIR_ENV: &[(&str, &str)] = &[
    ("claude", "CLAUDE_CONFIG_DIR"),
    ("codex", "CODEX_HOME"),
    ("kimi", "KIMI_CODE_HOME"),
    ("grok", "GROK_HOME"),
];

/// JS `ENGINE_NATIVE_DIR_REL` (host-native dir per engine, vs home).
pub const ENGINE_NATIVE_DIR_REL: &[(&str, &str)] = &[
    ("claude", ".claude"),
    ("codex", ".codex"),
    ("kimi", ".kimi"),
    ("grok", ".grok"),
];

/// JS `SHELL_BINARY_BASENAMES`.
pub const SHELL_BINARY_BASENAMES: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "ash", "ksh", "csh", "tcsh", "busybox",
];

/// Engine -> config-dir environment variable (`ENGINE_CONFIG_DIR_ENV`).
pub fn engine_config_dir_env(engine: &str) -> Option<&'static str> {
    ENGINE_CONFIG_DIR_ENV
        .iter()
        .find(|(k, _)| *k == engine)
        .map(|(_, v)| *v)
}

fn engine_native_rel(engine: &str) -> Option<&'static str> {
    ENGINE_NATIVE_DIR_REL
        .iter()
        .find(|(k, _)| *k == engine)
        .map(|(_, v)| *v)
}

/// JS seat-env `cleanText(raw)`: non-string/empty/`—`/`-` -> `None`.
pub fn clean_text(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s == "—" || s == "-" {
        return None;
    }
    Some(s.to_string())
}

/// JS `normalizeDirPath(p)`: realpath, falling back to lexical resolve.
pub fn normalize_dir_path(p: &Path) -> PathBuf {
    match std::fs::canonicalize(p) {
        Ok(v) => v,
        Err(_) => traits::resolve_absolute(p),
    }
}

fn is_host_native_engine_dir(engine: &str, dir: &Path, home_dir: &Path) -> bool {
    let Some(rel) = engine_native_rel(engine) else {
        return false;
    };
    if dir.as_os_str().is_empty() || home_dir.as_os_str().is_empty() {
        return false;
    }
    normalize_dir_path(dir) == normalize_dir_path(&home_dir.join(rel))
}

// ---------------------------------------------------------------------------
// Bundled engine-spec loader (JS `getEngineSpec` essentials)
// ---------------------------------------------------------------------------

/// The subset of a compiled `engines.json` engine spec this block
/// consumes (binary, kind, session-arg shape, resume templates,
/// match regex source, pane launcher, full-access flags, disable
/// flags, post-resume keys, screen rules, session store). Template
/// expansion mirrors JS `expandCmdTemplateTokens`/`inferBinary`.
#[derive(Debug, Clone, Default)]
pub struct EngineSpecLite {
    /// Engine id.
    pub id: String,
    /// Inferred binary name.
    pub binary: String,
    /// `kind` (`herdrNative` etc.).
    pub kind: Option<String>,
    /// `matchArgv` regex source.
    pub match_argv: Option<String>,
    /// Session subcommand word when `sessionArg.kind == "subcommand"`.
    pub session_subcommand: Option<String>,
    /// Session flag when `sessionArg.kind == "flag"`.
    pub session_flag: Option<String>,
    /// Session flag aliases.
    pub session_flag_aliases: Vec<String>,
    /// Expanded resume template tokens, standard form.
    pub resume_standard: Option<Vec<String>>,
    /// Expanded resume template tokens, full-access form.
    pub resume_full_access: Option<Vec<String>>,
    /// Pane launcher file name, when configured.
    pub pane_launcher: Option<String>,
    /// Full-access flags (explicit or diff-inferred).
    pub full_access_flags: Vec<String>,
    /// `subcli.disableNativeSubagentFlags`.
    pub disable_native_flags: Vec<String>,
    /// `subcli.canBeSubcli`.
    pub subcli_can_be: bool,
    /// `postResumeKeys.keys`.
    pub post_resume_keys: Vec<String>,
    /// `postResumeKeys.waitMs`.
    pub post_resume_wait_ms: i64,
    /// `screenRules.working` pattern sources.
    pub screen_working_patterns: Vec<String>,
    /// `screenRules.blocked` pattern sources.
    pub screen_blocked_patterns: Vec<String>,
    /// `screenRules.idle` pattern sources.
    pub screen_idle_patterns: Vec<String>,
    /// `screenRules.tailLines` (default 35 when configured).
    pub screen_tail_lines: i64,
    /// Whether `screenRules` is configured at all.
    pub has_screen_rules: bool,
    /// `halfDeadRules.patterns` raw pattern sources.
    pub half_dead_patterns: Vec<String>,
    /// `halfDeadRules.tailLines` (default 30).
    pub half_dead_tail_lines: i64,
    /// `trustKeys` key sequence.
    pub trust_keys: Vec<String>,
    /// `mail.unreadAlertMs` when configured (> 0).
    pub mail_unread_alert_ms: Option<i64>,
    /// Raw `sessionStore` object.
    pub session_store: Option<Value>,
    /// Raw `liveness` object.
    pub liveness: Option<Value>,
}

fn expand_template_tokens(
    tpl: Option<&str>,
    binary: &str,
    fa_flags: &[String],
) -> Option<Vec<String>> {
    let tpl = tpl?.trim();
    if tpl.is_empty() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for tok in tpl.split_whitespace() {
        if tok == "{binary}" {
            out.push(binary.to_string());
        } else if tok == "{fullAccessFlags}" {
            out.extend(fa_flags.iter().cloned());
        } else if tok.contains("{binary}") || tok.contains("{fullAccessFlags}") {
            let replaced = tok
                .replace("{binary}", binary)
                .replace("{fullAccessFlags}", &fa_flags.join(" "));
            out.extend(replaced.split_whitespace().map(str::to_string));
        } else {
            out.push(tok.to_string());
        }
    }
    Some(out)
}

fn infer_binary(id: &str, spec: &Value) -> String {
    if let Some(b) = spec.get("binary").and_then(Value::as_str) {
        let b = b.trim();
        if !b.is_empty() {
            return b.to_string();
        }
    }
    for cand in [
        spec.pointer("/launchCmd/standard"),
        spec.pointer("/resumeCmd/standard"),
        spec.pointer("/launchCmd/fullAccess"),
        spec.pointer("/resumeCmd/fullAccess"),
    ] {
        if let Some(s) = cand.and_then(Value::as_str) {
            let s = s.trim();
            if let Some(first) = s.split_whitespace().next()
                && !first.starts_with('{')
            {
                return first.to_string();
            }
        }
    }
    id.to_string()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn build_engine_specs(raw: &Value) -> BTreeMap<String, EngineSpecLite> {
    let engines = raw
        .get("engines")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    for (id, spec) in &engines {
        let binary = infer_binary(id, spec);
        let has_explicit_fa = spec.get("fullAccessFlags").is_some();
        let mut fa_flags = if has_explicit_fa {
            str_list(spec.get("fullAccessFlags"))
        } else {
            Vec::new()
        };
        let resume_std = expand_template_tokens(
            spec.pointer("/resumeCmd/standard").and_then(Value::as_str),
            &binary,
            &fa_flags,
        );
        let resume_fa = expand_template_tokens(
            spec.pointer("/resumeCmd/fullAccess")
                .and_then(Value::as_str),
            &binary,
            &fa_flags,
        );
        let launch_std = expand_template_tokens(
            spec.pointer("/launchCmd/standard").and_then(Value::as_str),
            &binary,
            &fa_flags,
        );
        let launch_fa = expand_template_tokens(
            spec.pointer("/launchCmd/fullAccess")
                .and_then(Value::as_str),
            &binary,
            &fa_flags,
        );
        if !has_explicit_fa {
            // JS diffFlagTokens(launchStd, launchFa) multiset diff.
            let mut counts: HashMap<String, usize> = HashMap::new();
            if let Some(lt) = &launch_std {
                for t in lt {
                    *counts.entry(t.clone()).or_default() += 1;
                }
            }
            let mut diff = Vec::new();
            if let Some(lt) = &launch_fa {
                for t in lt {
                    match counts.get_mut(t) {
                        Some(c) if *c > 0 => *c -= 1,
                        _ => diff.push(t.clone()),
                    }
                }
            }
            fa_flags = diff;
        }
        // Re-expand resume with the final fa flags when they were
        // inferred (JS expands once with explicit flags; inference
        // only matters for specs without an explicit list, where the
        // templates carry no {fullAccessFlags} placeholder in
        // practice — keep the first expansion for fidelity).
        let _ = (resume_std.clone(), resume_fa.clone());
        let session_arg = spec.get("sessionArg");
        let (subcommand, flag, aliases) = match session_arg {
            Some(sa) if sa.get("kind").and_then(Value::as_str) == Some("subcommand") => (
                Some(
                    sa.get("word")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|w| !w.is_empty())
                        .unwrap_or("resume")
                        .to_string(),
                ),
                None,
                Vec::new(),
            ),
            Some(sa) => {
                let flag = sa
                    .get("flag")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .map(str::to_string);
                (None, flag, str_list(sa.get("aliases")))
            }
            None => (None, None, Vec::new()),
        };
        out.insert(
            id.clone(),
            EngineSpecLite {
                id: id.clone(),
                binary,
                kind: spec.get("kind").and_then(Value::as_str).map(str::to_string),
                match_argv: spec
                    .get("matchArgv")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                session_subcommand: subcommand,
                session_flag: flag,
                session_flag_aliases: aliases,
                resume_standard: resume_std,
                resume_full_access: resume_fa,
                pane_launcher: spec
                    .get("paneLauncher")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                full_access_flags: fa_flags,
                disable_native_flags: str_list(spec.pointer("/subcli/disableNativeSubagentFlags")),
                subcli_can_be: spec.pointer("/subcli/canBeSubcli") == Some(&Value::Bool(true)),
                post_resume_keys: str_list(spec.pointer("/postResumeKeys/keys")),
                post_resume_wait_ms: spec
                    .pointer("/postResumeKeys/waitMs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                screen_working_patterns: str_list(spec.pointer("/screenRules/working")),
                screen_blocked_patterns: str_list(spec.pointer("/screenRules/blocked")),
                screen_idle_patterns: str_list(spec.pointer("/screenRules/idle")),
                screen_tail_lines: spec
                    .pointer("/screenRules/tailLines")
                    .and_then(Value::as_i64)
                    .filter(|v| *v > 0)
                    .unwrap_or(35),
                has_screen_rules: spec.get("screenRules").is_some(),
                half_dead_patterns: str_list(spec.pointer("/halfDeadRules/patterns"))
                    .into_iter()
                    .filter(|p| !p.trim().is_empty())
                    .collect(),
                half_dead_tail_lines: spec
                    .pointer("/halfDeadRules/tailLines")
                    .and_then(Value::as_i64)
                    .filter(|v| *v > 0)
                    .unwrap_or(30),
                trust_keys: str_list(spec.get("trustKeys")),
                mail_unread_alert_ms: spec
                    .pointer("/mail/unreadAlertMs")
                    .and_then(Value::as_i64)
                    .filter(|v| *v > 0),
                session_store: spec.get("sessionStore").cloned(),
                liveness: spec.get("liveness").cloned(),
            },
        );
    }
    out
}

/// Hot-reload cache key: resolved registry path + size + mtime,
/// mirroring the JS `loadEngines` `_cachedStamp` (`mtimeMs:size`).
type EngineSpecsStamp = (String, u64, u128);

type EngineSpecsCacheEntry = (
    Option<EngineSpecsStamp>,
    &'static BTreeMap<String, EngineSpecLite>,
);

static ENGINE_SPECS_CACHE: Mutex<Option<EngineSpecsCacheEntry>> = Mutex::new(None);

fn engines_stamp() -> Option<EngineSpecsStamp> {
    let empty = Path::new("");
    let path = codinghub_engines::resolve_engines_json_path(empty, empty)?;
    let (size, mtime_ms) = match std::fs::metadata(&path) {
        Ok(meta) => (
            meta.len(),
            meta.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0),
        ),
        Err(_) => (0, 0),
    };
    Some((path.to_string_lossy().to_string(), size, mtime_ms))
}

fn build_specs_from_raw(raw: &Value) -> BTreeMap<String, EngineSpecLite> {
    build_engine_specs(raw)
}

/// Load engine specs from an explicit `engines.json` override through
/// the `codinghub-engines` loader (no compile-time snapshot).
pub fn load_engine_specs_with_override(
    override_path: &Path,
) -> Result<BTreeMap<String, EngineSpecLite>, String> {
    let (raw, _) = codinghub_engines::load_raw_engines_json(Some(override_path), None, None)
        .map_err(|e| e.to_string())?;
    Ok(build_specs_from_raw(&raw))
}

/// Engine specs via the `codinghub-engines` runtime registry lookup
/// with mtime/size hot reload (JS `loadEngines().engines`): the
/// active `engines.json` is re-read whenever its stamp changes; the
/// bundled copy is only the fallback when no on-disk registry
/// resolves. Each reload leaks its map so outstanding `&'static`
/// references stay valid (reloads are rare and bounded by edits).
///
/// C1464 §9: an on-disk `engines.json` that exists but does not
/// parse is a hard error — never a silent fall back to the
/// compile-time bundled snapshot. [`try_load_engine_specs`] surfaces
/// that error as `Err`; [`load_engine_specs`] panics with the same
/// message (its `&'static` signature has no error channel).
pub fn try_load_engine_specs() -> Result<&'static BTreeMap<String, EngineSpecLite>, String> {
    let stamp = engines_stamp();
    {
        let guard = ENGINE_SPECS_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, specs)) = guard.as_ref()
            && cached_stamp == &stamp
        {
            return Ok(specs);
        }
    }
    // Strict on-disk registry: a resolved path that exists must
    // parse as a JSON object; corruption errors instead of falling
    // back to the bundled snapshot.
    let raw: Value = match &stamp {
        Some((path_str, _, _)) if Path::new(path_str).exists() => {
            let path = PathBuf::from(path_str);
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("failed to read engines.json {}: {e}", path.display()))?;
            let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                format!("failed to parse engines.json {}: {e}", path.display())
            })?;
            if !parsed.is_object() {
                return Err(format!(
                    "engines.json must be a JSON object: {}",
                    path.display()
                ));
            }
            parsed
        }
        _ => codinghub_engines::load_raw_engines_json(None, None, None)
            .map(|(raw, _)| raw)
            .map_err(|e| e.to_string())?,
    };
    let specs: &'static BTreeMap<String, EngineSpecLite> =
        Box::leak(Box::new(build_engine_specs(&raw)));
    let mut guard = ENGINE_SPECS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some((stamp, specs));
    Ok(specs)
}

/// Panicking shell over [`try_load_engine_specs`] (see its docs for
/// the C1464 §9 corrupt-registry rule).
pub fn load_engine_specs() -> &'static BTreeMap<String, EngineSpecLite> {
    match try_load_engine_specs() {
        Ok(specs) => specs,
        Err(e) => panic!("engines.json corrupt: {e}"),
    }
}

/// JS `getEngineSpec(engine)` over the bundled catalog.
pub fn get_engine_spec(engine: &str) -> Option<&'static EngineSpecLite> {
    if engine.is_empty() {
        return None;
    }
    load_engine_specs().get(engine)
}

/// JS `isEngineArgv(fgArgv)`: any compiled `matchArgv` regex hits.
pub fn is_engine_argv(fg_argv: &str) -> bool {
    if fg_argv.is_empty() {
        return false;
    }
    load_engine_specs().values().any(|spec| {
        spec.match_argv
            .as_deref()
            .is_some_and(|pat| regex::Regex::new(pat).is_ok_and(|re| re.is_match(fg_argv)))
    })
}

/// JS `isIdleShell` belongs to revive, but the shell-token test is
/// shared: `!isEngineArgv && /\b(sh|bash|zsh|fish)\b/`.
pub fn is_idle_shell(fg_argv: &str) -> bool {
    !is_engine_argv(fg_argv)
        && regex::Regex::new(r"\b(sh|bash|zsh|fish)\b")
            .map(|re| re.is_match(fg_argv))
            .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// resolveSeatAccountHome
// ---------------------------------------------------------------------------

/// Parameters for [`resolve_seat_account_home`] (JS options object).
#[derive(Debug, Clone, Default)]
pub struct ResolveSeatAccountHomeParams {
    /// Engine id.
    pub engine: Option<String>,
    /// Terminal labels.
    pub labels: BTreeMap<String, String>,
    /// Proc-derived config dir candidate.
    pub proc_config_dir: Option<String>,
    /// Persisted seat-env row, when any.
    pub persisted_seat_env: Option<SeatEnv>,
    /// Isolated instance (disables resolution entirely).
    pub isolated: bool,
    /// Host home override (`None` = os homedir).
    pub host_home: Option<PathBuf>,
}

/// JS `resolveSeatAccountHome({...})`: candidates in order
/// `agent_panel.account_home` label → `agent_panel.instance_dir` label
/// → proc config dir → persisted `accountHome`; first non-empty wins,
/// `~` expands against the host home. Null for isolated seats,
/// non-config-dir engines, no candidates, the host home itself, or a
/// host-native engine dir (`~/.claude` etc.).
pub fn resolve_seat_account_home(params: &ResolveSeatAccountHomeParams) -> Option<String> {
    if params.isolated {
        return None;
    }
    let eng = clean_text(params.engine.as_deref())?;
    engine_config_dir_env(&eng)?;
    let home = params
        .host_home
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| crate::test_guard::home_dir_path(None));
    let from_label = |key: &str| -> String {
        params
            .labels
            .get(key)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let from_proc = params
        .proc_config_dir
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    let from_persisted = params
        .persisted_seat_env
        .as_ref()
        .and_then(|s| s.account_home.as_deref())
        .map(str::trim)
        .unwrap_or_default();
    let raw = {
        let a = from_label("agent_panel.account_home");
        let b = from_label("agent_panel.instance_dir");
        if !a.is_empty() {
            a
        } else if !b.is_empty() {
            b
        } else if !from_proc.is_empty() {
            from_proc.to_string()
        } else {
            from_persisted.to_string()
        }
    };
    if raw.is_empty() {
        return None;
    }
    let expanded = roster::expand_tilde(&raw, &home)?;
    if normalize_dir_path(Path::new(&expanded)) == normalize_dir_path(&home) {
        return None;
    }
    if is_host_native_engine_dir(&eng, Path::new(&expanded), &home) {
        return None;
    }
    Some(expanded)
}

// ---------------------------------------------------------------------------
// /proc environ probing
// ---------------------------------------------------------------------------

/// Injectable `/proc/<pid>/environ` reader (JS `opts.readProcEnvVar`):
/// returns the raw value, or `None` when unreadable (JS null/undefined).
pub type ProcEnvReaderFn = Arc<dyn Fn(i64, &str, &Path) -> Option<String> + Send + Sync>;

/// Outcome of `probeLiveProcEnvVar` distinguishing unreadable from
/// readable-but-unset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcEnvProbe {
    /// Whether the environ file (or injected reader) answered.
    pub readable: bool,
    /// Trimmed value when readable and non-empty.
    pub value: Option<String>,
}

/// Real `/proc/<pid>/environ` reader (read-only file under `proc_root`).
pub fn read_proc_env_var_real(pid: i64, name: &str, proc_root: &Path) -> Option<String> {
    let bytes = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    let prefix = format!("{name}=");
    for entry in bytes.split(|b| *b == 0) {
        if let Some(v) = entry.strip_prefix(prefix.as_bytes()) {
            return Some(String::from_utf8_lossy(v).to_string());
        }
    }
    None
}

/// JS `probeLiveProcEnvVar(pid, varName, opts)`.
pub fn probe_live_proc_env_var(
    pid: Option<i64>,
    var_name: &str,
    proc_root: &Path,
    reader: Option<&ProcEnvReaderFn>,
) -> ProcEnvProbe {
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return ProcEnvProbe::default();
    };
    if var_name.is_empty() {
        return ProcEnvProbe::default();
    }
    if let Some(read) = reader {
        return match read(pid, var_name, proc_root) {
            Some(value) => {
                let trimmed = value.trim();
                ProcEnvProbe {
                    readable: true,
                    value: if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    },
                }
            }
            None => ProcEnvProbe::default(),
        };
    }
    match std::fs::read(proc_root.join(pid.to_string()).join("environ")) {
        Ok(bytes) => {
            let prefix = format!("{var_name}=");
            for entry in bytes.split(|b| *b == 0) {
                if let Some(v) = entry.strip_prefix(prefix.as_bytes()) {
                    let val = String::from_utf8_lossy(v).trim().to_string();
                    return ProcEnvProbe {
                        readable: true,
                        value: if val.is_empty() { None } else { Some(val) },
                    };
                }
            }
            ProcEnvProbe {
                readable: true,
                value: None,
            }
        }
        Err(_) => ProcEnvProbe::default(),
    }
}

/// JS `readLiveProcHome(pid, opts)`: absolute `HOME` from environ.
pub fn read_live_proc_home(
    pid: Option<i64>,
    proc_root: &Path,
    reader: Option<&ProcEnvReaderFn>,
) -> Option<String> {
    let pid = pid.filter(|p| *p > 0)?;
    let value = match reader {
        Some(read) => read(pid, "HOME", proc_root),
        None => read_proc_env_var_real(pid, "HOME", proc_root),
    }?;
    let home = value.trim();
    if !home.is_empty() && Path::new(home).is_absolute() {
        Some(home.to_string())
    } else {
        None
    }
}

fn resolve_non_native_account_dir(
    engine: &str,
    raw_dir: Option<&str>,
    home_dir: &Path,
) -> Option<String> {
    let cleaned = clean_text(raw_dir)?;
    let expanded = roster::expand_tilde(&cleaned, home_dir)?;
    if is_host_native_engine_dir(engine, Path::new(&expanded), home_dir) {
        return None;
    }
    if Path::new(&expanded).exists() {
        Some(expanded)
    } else {
        None
    }
}

fn proc_value_is_native_or_unset(engine: &str, raw_value: Option<&str>, home_dir: &Path) -> bool {
    let Some(cleaned) = clean_text(raw_value) else {
        return true;
    };
    match roster::expand_tilde(&cleaned, home_dir) {
        Some(expanded) => is_host_native_engine_dir(engine, Path::new(&expanded), home_dir),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// foregroundIsSeatEngine / probeLiveSeatEnv
// ---------------------------------------------------------------------------

/// Foreground argv tokens (JS `foregroundTokens`): array entries are
/// stringified and empties dropped; a string splits on whitespace.
pub fn foreground_tokens(info: &TerminalObservation) -> Vec<String> {
    info.fg_argv.iter().filter(|t| !t.is_empty()).cloned().collect()
}

fn basename_lower(token: &str) -> String {
    token.rsplit('/').next().unwrap_or(token).trim_start_matches('-').to_lowercase()
}

/// Shared guard for `agy` HOME probing (C2087): live `agy` always calibrates;
/// launch wrapper script (`shell <script>`) only fills when label is absent;
/// bare shells and other commands (`cargo`, `git`, …) never overwrite.
pub fn should_probe_agy_home(info: &TerminalObservation, has_label: bool) -> bool {
    if foreground_is_seat_engine(Some("agy"), info) { return true; }
    if has_label { return false; }
    let tokens = foreground_tokens(info);
    let b0 = tokens.first().map(|t| basename_lower(t)).unwrap_or_default();
    SHELL_BINARY_BASENAMES.contains(&b0.as_str())
        && tokens.iter().skip(1).any(|a| !a.is_empty() && !a.starts_with('-'))
}

/// JS `foregroundIsSeatEngine(engine, info)`: the foreground binary
/// must be this seat's engine (spec binary / matchArgv / engine-named
/// binary), never a bare shell.
pub fn foreground_is_seat_engine(engine: Option<&str>, info: &TerminalObservation) -> bool {
    let tokens = foreground_tokens(info);
    let Some(first) = tokens.first() else { return false; };
    let b0 = basename_lower(first);
    if b0.is_empty() || SHELL_BINARY_BASENAMES.contains(&b0.as_str()) { return false; }
    let Some(eng) = clean_text(engine) else { return false; };
    if let Some(spec) = get_engine_spec(&eng) {
        if let Some(binary) = clean_text(Some(&spec.binary)) && b0 == binary.rsplit('/').next().unwrap_or(&binary).to_lowercase() { return true; }
        if let Some(pat) = &spec.match_argv && let Ok(re) = regex::Regex::new(pat) {
            let head: Vec<&str> = tokens.iter().take(2).map(String::as_str).collect();
            if re.is_match(&head.join(" ")) { return true; }
        }
    }
    b0 == eng || b0 == format!("{eng}-code") || b0 == format!("{eng}-cli")
}

/// JS `resolveInstanceDir(info, opts)`: labelled dir (must really
/// contain `run-session.sh`), else an argv/fgArgv `run-session.sh`
/// absolute path that exists.
pub fn resolve_instance_dir(info: &TerminalObservation, home_dir: &Path) -> Option<String> {
    if let Some(labelled) = clean_text(
        info.labels
            .get("agent_panel.instance_dir")
            .map(String::as_str),
    ) && let Some(dir) = roster::expand_tilde(&labelled, home_dir)
        && Path::new(&dir).join("run-session.sh").exists()
    {
        return Some(dir);
    }
    let haystack = info.fg_argv.join(" ");
    let re = regex::Regex::new(r#"(/[^\s'"`]+run-session\.sh)\b"#).ok()?;
    for capture in re.captures_iter(&haystack) {
        if let Some(m) = capture.get(1)
            && Path::new(m.as_str()).exists()
        {
            return Path::new(m.as_str())
                .parent()
                .map(|p| p.to_string_lossy().to_string());
        }
    }
    None
}

/// Options for [`probe_live_seat_env`] (JS `opts`).
#[derive(Clone, Default)]
pub struct ProbeOptions {
    /// Home dir override (`None` = `$HOME`).
    pub home_dir: Option<PathBuf>,
    /// Proc root override (default `/proc`).
    pub proc_root: Option<PathBuf>,
    /// Injected proc-env reader (JS `opts.readProcEnvVar`).
    pub read_proc_env_var: Option<ProcEnvReaderFn>,
}

impl ProbeOptions {
    fn home(&self, env: &HashMap<String, String>) -> PathBuf {
        self.home_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| crate::test_guard::home_dir_path(Some(env)))
    }
    fn proc_root(&self) -> PathBuf {
        self.proc_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PROC_ROOT))
    }
}

/// Probed live seat environment (JS `probeLiveSeatEnv` return object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProbedSeatEnv {
    /// Seat name.
    pub name: String,
    /// Engine id (`—` when the member carries none).
    pub engine: String,
    /// Native session id (`—` when absent).
    pub native_id: String,
    /// Account home directory, when probed.
    pub account_home: Option<String>,
    /// Isolated instance directory, when probed.
    pub instance_dir: Option<String>,
}

/// JS `probeLiveSeatEnv(member, hcTermInfo, opts)`: `None` for a
/// missing/error/dead terminal observation or the human seat —
/// callers must then retain any persisted record.
pub fn probe_live_seat_env(
    member: &RosterMember,
    info: &TerminalObservation,
    opts: &ProbeOptions,
    env: &HashMap<String, String>,
) -> Option<ProbedSeatEnv> {
    if info.error || info.state.as_deref() != Some("live") {
        return None;
    }
    let name = clean_text(Some(&member.name)).or_else(|| clean_text(Some(&member.role)))?;
    if name == "human" {
        return None;
    }
    let engine = clean_text(member.engine.as_deref());
    let native_id = clean_text(member.native_id.as_deref());
    let home_dir = opts.home(env);
    let proc_root = opts.proc_root();
    let labels = &info.labels;
    let label = |key: &str| labels.get(key).and_then(|v| clean_text(Some(v)));
    let instance_dir = resolve_instance_dir(info, &home_dir);

    let mut account_home: Option<String> = None;
    if instance_dir.is_none() {
        let agy_label = label("codinghub.agy_home");
        let account_label = label("agent_panel.account_home");
        let cfg_env_var = engine.as_deref().and_then(engine_config_dir_env);
        if engine.as_deref() == Some("agy") {
            account_home = should_probe_agy_home(info, agy_label.is_some())
                .then(|| read_live_proc_home(info.fg_pid, &proc_root, opts.read_proc_env_var.as_ref())).flatten().or(agy_label);
        } else if let (Some(eng), Some(cfg_var)) = (&engine, cfg_env_var) {
            let proc_probe = probe_live_proc_env_var(
                info.fg_pid,
                cfg_var,
                &proc_root,
                opts.read_proc_env_var.as_ref(),
            );
            if proc_probe.readable {
                if let Some(from_proc) =
                    resolve_non_native_account_dir(eng, proc_probe.value.as_deref(), &home_dir)
                {
                    account_home = Some(from_proc);
                } else if foreground_is_seat_engine(Some(eng), info)
                    && proc_value_is_native_or_unset(eng, proc_probe.value.as_deref(), &home_dir)
                {
                    account_home = None;
                } else {
                    let inst_label = label("agent_panel.instance_dir");
                    account_home =
                        resolve_non_native_account_dir(eng, account_label.as_deref(), &home_dir)
                            .or_else(|| {
                                resolve_non_native_account_dir(
                                    eng,
                                    inst_label.as_deref(),
                                    &home_dir,
                                )
                            });
                }
            } else {
                let inst_label = label("agent_panel.instance_dir");
                account_home =
                    resolve_non_native_account_dir(eng, account_label.as_deref(), &home_dir)
                        .or_else(|| {
                            resolve_non_native_account_dir(eng, inst_label.as_deref(), &home_dir)
                        });
            }
        } else {
            account_home = agy_label.or(account_label);
        }
    }

    Some(ProbedSeatEnv {
        name,
        engine: engine.unwrap_or_else(|| "—".to_string()),
        native_id: native_id.unwrap_or_else(|| "—".to_string()),
        account_home,
        instance_dir,
    })
}

impl From<ProbedSeatEnv> for SeatEnv {
    fn from(p: ProbedSeatEnv) -> Self {
        SeatEnv {
            name: p.name,
            engine: p.engine,
            native_id: p.native_id,
            account_home: p.account_home,
            instance_dir: p.instance_dir,
        }
    }
}

// ---------------------------------------------------------------------------
// Label setter (JS invokeLabelSetter / setSeatLabel)
// ---------------------------------------------------------------------------

/// Result of one `hc label` attempt (JS `{ok, error?}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelSetResult {
    /// Whether the label write succeeded.
    pub ok: bool,
    /// Failure text when `ok` is false.
    pub error: Option<String>,
}

impl LabelSetResult {
    /// Successful label write.
    pub fn success() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }
    /// Failed label write with the JS-style message.
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
        }
    }
}

/// Injectable label setter `(term, key, value) -> result`
/// (JS `opts.setLabel` / `opts.hcLabel`).
pub type SetLabelFn = Arc<dyn Fn(&str, &str, &str) -> LabelSetResult + Send + Sync>;

/// Observation provider (JS `hcGet`): terminal id -> observation.
pub type GetTerminalFn = Arc<dyn Fn(&str) -> Option<TerminalObservation> + Send + Sync>;

/// One calibrated label recorded by a sync (JS `labelsUpdated` rows;
/// the agy calibration row carries no `key` in JS).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LabelUpdate {
    /// Terminal the label was written on.
    pub term: String,
    /// Label key (`None` for the JS agy-home calibration row shape).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Previous label value.
    pub from: Option<String>,
    /// New label value (`""` when clearing).
    pub to: String,
}

/// Per-project sync result (JS `syncProjectSeatEnv` return object).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncProjectResult {
    /// Whether the sync succeeded.
    pub ok: bool,
    /// Whether the roster section changed.
    pub changed: bool,
    /// Persisted seat-env row count after the write.
    pub count: usize,
    /// Entries considered for persistence (JS `seats`).
    pub seats: Vec<SeatEnv>,
    /// Labels calibrated during the sync.
    pub labels_updated: Vec<LabelUpdate>,
    /// Last label-calibration error, when any (JS `labelError`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_error: Option<String>,
    /// Error text when `ok` is false (JS `error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Options for [`sync_project_seat_env`] (JS `opts`).
#[derive(Clone, Default)]
pub struct SyncOptions {
    /// Environment map for roster/test-guard decisions
    /// (`None` = per-call process environment snapshot).
    pub env: Option<HashMap<String, String>>,
    /// Home dir override (`None` = `$HOME` from `env`).
    pub home_dir: Option<PathBuf>,
    /// Proc root override (default `/proc`).
    pub proc_root: Option<PathBuf>,
    /// Injected proc-env reader (JS `opts.readProcEnvVar`).
    pub read_proc_env_var: Option<ProcEnvReaderFn>,
    /// Terminal gateway fallback for observations (JS default `hcGet`).
    pub terminal_io: Option<Arc<dyn TerminalIo>>,
    /// Observation provider (JS `opts.hcGet`).
    pub get_terminal: Option<GetTerminalFn>,
    /// Label setter (JS `opts.setLabel`/`opts.hcLabel`; the default
    /// `hc label` subprocess is supplied by the final assembly as a
    /// closure, never spawned from this crate).
    pub set_label: Option<SetLabelFn>,
}

impl SyncOptions {
    fn env_map(&self) -> HashMap<String, String> {
        match &self.env {
            Some(env) => env.clone(),
            None => crate::test_guard::process_env(),
        }
    }
    fn home(&self, env: &HashMap<String, String>) -> PathBuf {
        self.home_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| crate::test_guard::home_dir_path(Some(env)))
    }
    fn get_terminal(&self, root: &Path, term: &str) -> Option<TerminalObservation> {
        if let Some(get) = &self.get_terminal {
            return get(term);
        }
        let io = self.terminal_io.as_ref()?;
        if let Ok(Some(snap)) = io.get_terminal(term) {
            return Some(crate::watchdog::observation_from_snapshot(Some(&snap)));
        }
        let snapshots = io.list_terminals(root).ok()?;
        let snap = snapshots.iter().find(|s| {
            s.hc_term == term
                || s.address.as_deref() == Some(term)
                || s.name.as_deref() == Some(term)
        })?;
        Some(crate::watchdog::observation_from_snapshot(Some(snap)))
    }
    fn set_label(&self, term: &str, key: &str, value: &str) -> LabelSetResult {
        match &self.set_label {
            Some(set) => set(term, key, value),
            None => match &self.terminal_io {
                Some(io) => match io.set_label(term, key, value) {
                    Ok(()) => LabelSetResult::success(),
                    Err(e) => LabelSetResult::failure(e.message.clone()),
                },
                None => LabelSetResult::failure("label setter not configured"),
            },
        }
    }
}

fn read_roster_for_sync(
    root: &Path,
    home_dir: &Path,
    env: &HashMap<String, String>,
) -> Result<Roster, String> {
    let rp = root.join("ledger").join("roster.md");
    let text = std::fs::read_to_string(&rp).map_err(|e| e.to_string())?;
    Ok(roster::parse_roster_content_with_env(
        &text,
        &roster::ParseRosterOptions {
            include_human: true,
            home_dir: Some(home_dir.to_path_buf()),
            ..Default::default()
        },
        env,
    ))
}

/// JS `syncProjectSeatEnv(projectRoot, opts)`: probe every live seat
/// with a terminal, calibrate `codinghub.agy_home` /
/// `agent_panel.account_home` labels where the JS rules allow, then
/// persist the `## 席位环境` section through
/// `upsert_roster_seat_env` (test-guarded; unchanged = zero writes).
/// Dead shells / failed probes never erase a persisted record.
/// Returns a result object instead of throwing (JS catch -> `error`).
pub fn sync_project_seat_env(project_root: &Path, opts: &SyncOptions) -> SyncProjectResult {
    let mut result = SyncProjectResult::default();
    let env = opts.env_map();
    let run = (|| -> Result<(), String> {
        let root = traits::resolve_absolute(project_root);
        crate::test_guard::assert_writable_root_with_env(&root, "syncProjectSeatEnv", &env)
            .map_err(|e| e.to_string())?;
        let home_dir = opts.home(&env);
        let proc_root = opts
            .proc_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PROC_ROOT));
        let roster = read_roster_for_sync(&root, &home_dir, &env)?;
        let mut persisted_by_name: HashMap<String, SeatEnv> = HashMap::new();
        for s in &roster.seat_envs {
            if let Some(n) = clean_text(Some(&s.name)) {
                persisted_by_name.insert(n, s.clone());
            }
        }
        let probe_opts = ProbeOptions {
            home_dir: Some(home_dir.clone()),
            proc_root: Some(proc_root.clone()),
            read_proc_env_var: opts.read_proc_env_var.clone(),
        };
        let mut entries: Vec<SeatEnv> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for member in &roster.members {
            let name = clean_text(Some(&member.name)).or_else(|| clean_text(Some(&member.role)));
            let Some(name) = name.filter(|n| n != "human") else {
                continue;
            };
            if seen.contains(&name) {
                continue;
            }
            let Some(term) = clean_text(member.hc_term.as_deref()) else {
                continue; // no terminal: no probe, no record clearing
            };
            seen.insert(name.clone());
            let info = opts.get_terminal(&root, &term);
            let Some(info) = info.filter(|g| !g.error && g.state.as_deref() == Some("live")) else {
                continue; // dead shell / powered off: keep persisted record
            };
            let labels = &info.labels;
            let label = |key: &str| labels.get(key).and_then(|v| clean_text(Some(v)));
            let cfg_env_var = member.engine.as_deref().and_then(engine_config_dir_env);
            let mut cfg_probe: Option<ProcEnvProbe> = None;
            if member.engine.as_deref() == Some("agy") {
                let cur = label("codinghub.agy_home");
                let env_home = should_probe_agy_home(&info, cur.is_some())
                    .then(|| read_live_proc_home(info.fg_pid, &proc_root, opts.read_proc_env_var.as_ref())).flatten();
                if let Some(env_home) = &env_home
                    && cur.as_deref() != Some(env_home.as_str())
                {
                    let set = opts.set_label(&term, "codinghub.agy_home", env_home);
                    if set.ok {
                        result.labels_updated.push(LabelUpdate {
                            term: term.clone(),
                            key: None,
                            from: cur,
                            to: env_home.clone(),
                        });
                    } else if let Some(e) = set.error {
                        result.label_error = Some(e);
                    }
                }
            } else if let (Some(cfg_var), Some(eng)) = (cfg_env_var, member.engine.as_deref())
                && resolve_instance_dir(&info, &home_dir).is_none()
            {
                let probe = probe_live_proc_env_var(
                    info.fg_pid,
                    cfg_var,
                    &proc_root,
                    opts.read_proc_env_var.as_ref(),
                );
                if probe.readable {
                    let live_home =
                        resolve_non_native_account_dir(eng, probe.value.as_deref(), &home_dir);
                    let cur = label("agent_panel.account_home");
                    let can_clear_stale = live_home.is_none()
                        && foreground_is_seat_engine(member.engine.as_deref(), &info)
                        && proc_value_is_native_or_unset(eng, probe.value.as_deref(), &home_dir);
                    if let Some(live_home) = &live_home
                        && cur.as_deref() != Some(live_home.as_str())
                    {
                        let set = opts.set_label(&term, "agent_panel.account_home", live_home);
                        if set.ok {
                            result.labels_updated.push(LabelUpdate {
                                term: term.clone(),
                                key: Some("agent_panel.account_home".to_string()),
                                from: cur,
                                to: live_home.clone(),
                            });
                        } else if let Some(e) = set.error {
                            result.label_error = Some(e);
                        }
                    } else if live_home.is_none() && cur.is_some() && can_clear_stale {
                        let set = opts.set_label(&term, "agent_panel.account_home", "");
                        if set.ok {
                            result.labels_updated.push(LabelUpdate {
                                term: term.clone(),
                                key: Some("agent_panel.account_home".to_string()),
                                from: cur,
                                to: String::new(),
                            });
                        } else if let Some(e) = set.error {
                            result.label_error = Some(e);
                        }
                    }
                    // every other case: foreground not confirmably
                    // this engine / value set but dir missing ->
                    // keep the existing label untouched.
                }
                cfg_probe = Some(probe);
            }

            let Some(probed) = probe_live_seat_env(member, &info, &probe_opts, &env) else {
                continue;
            };
            if cfg_env_var.is_some()
                && probed.instance_dir.is_none()
                && probed.account_home.is_some()
            {
                let cur = label("agent_panel.account_home");
                let readable = cfg_probe.as_ref().is_some_and(|p| p.readable);
                if !readable && cur.as_deref() != probed.account_home.as_deref() {
                    let to = probed.account_home.clone().expect("checked above");
                    let set = opts.set_label(&term, "agent_panel.account_home", &to);
                    if set.ok {
                        result.labels_updated.push(LabelUpdate {
                            term: term.clone(),
                            key: Some("agent_panel.account_home".to_string()),
                            from: cur,
                            to,
                        });
                    } else if let Some(e) = set.error {
                        result.label_error = Some(e);
                    }
                }
            }
            if probed.account_home.is_none() && probed.instance_dir.is_none() {
                let Some(prev) = persisted_by_name.get(&name) else {
                    continue;
                };
                let live_engine = clean_text(member.engine.as_deref());
                let live_native = clean_text(member.native_id.as_deref());
                let confirmed_native = cfg_env_var.is_some()
                    && cfg_probe.as_ref().is_some_and(|p| p.readable)
                    && foreground_is_seat_engine(member.engine.as_deref(), &info)
                    && proc_value_is_native_or_unset(
                        member.engine.as_deref().unwrap_or(""),
                        cfg_probe.as_ref().and_then(|p| p.value.as_deref()),
                        &home_dir,
                    );
                if confirmed_native {
                    entries.push(SeatEnv {
                        name: probed.name.clone(),
                        engine: live_engine
                            .or_else(|| clean_text(Some(&prev.engine)))
                            .unwrap_or_else(|| probed.engine.clone()),
                        native_id: live_native
                            .or_else(|| clean_text(Some(&prev.native_id)))
                            .unwrap_or_else(|| probed.native_id.clone()),
                        account_home: None,
                        instance_dir: None,
                    });
                } else if live_engine.is_some() && clean_text(Some(&prev.engine)) != live_engine {
                    entries.push(SeatEnv {
                        name: probed.name.clone(),
                        engine: live_engine.expect("checked above"),
                        native_id: live_native.unwrap_or_else(|| probed.native_id.clone()),
                        account_home: None,
                        instance_dir: None,
                    });
                } else {
                    entries.push(SeatEnv {
                        name: name.clone(),
                        engine: live_engine
                            .or_else(|| clean_text(Some(&prev.engine)))
                            .unwrap_or_else(|| probed.engine.clone()),
                        native_id: live_native
                            .or_else(|| clean_text(Some(&prev.native_id)))
                            .unwrap_or_else(|| probed.native_id.clone()),
                        account_home: prev.account_home.clone(),
                        instance_dir: prev.instance_dir.clone(),
                    });
                }
                continue;
            }
            entries.push(SeatEnv::from(probed));
        }

        let written = roster::upsert_roster_seat_env_with_env(
            &root,
            &entries,
            &roster::UpsertSeatEnvOptions {
                home_dir: Some(home_dir),
            },
            &env,
        )
        .map_err(|e| e.to_string())?;
        result.ok = written.ok;
        result.changed = written.changed;
        result.count = written.count;
        result.seats = entries;
        if let Some(e) = written.error {
            result.error = Some(e);
        }
        Ok(())
    })();
    if let Err(e) = run {
        result.error = Some(e);
    }
    result
}

/// One project's row inside [`SyncAllResult`] (JS `{root, ...result}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncAllProjectEntry {
    /// Project root directory.
    pub root: String,
    /// Flattened per-project sync result fields.
    #[serde(flatten)]
    pub result: SyncProjectResult,
}

/// JS `syncAllActiveProjectsSeatEnv` return object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncAllResult {
    /// Every synced project ok.
    pub ok: bool,
    /// Any project changed.
    pub changed: bool,
    /// Total seat-env entries across projects.
    pub count: usize,
    /// Per-project rows.
    pub projects: Vec<SyncAllProjectEntry>,
    /// Aggregate error when the registry walk itself failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Options for [`sync_all_active_projects_seat_env`].
#[derive(Clone, Default)]
pub struct SyncAllOptions {
    /// Per-project sync options.
    pub sync: SyncOptions,
    /// Registry file override (JS `opts.registryFile`).
    pub registry_path: Option<PathBuf>,
}

/// JS `syncAllActiveProjectsSeatEnv(opts)`: every registered project
/// that exists and carries `ledger/roster.md`, synced in isolation.
pub fn sync_all_active_projects_seat_env(opts: &SyncAllOptions) -> SyncAllResult {
    let env = opts.sync.env_map();
    let registry_path = opts
        .registry_path
        .clone()
        .unwrap_or_else(|| roster::get_registry_path_with_env(&env));
    let mut projects = Vec::new();
    for dir in roster::read_registry_project_dirs(&registry_path) {
        if !dir.exists() || !dir.join("ledger").join("roster.md").exists() {
            continue;
        }
        let result = sync_project_seat_env(&dir, &opts.sync);
        projects.push(SyncAllProjectEntry {
            root: dir.to_string_lossy().to_string(),
            result,
        });
    }
    SyncAllResult {
        ok: projects.iter().all(|p| p.result.ok),
        changed: projects.iter().any(|p| p.result.changed),
        count: projects.iter().map(|p| p.result.count).sum(),
        projects,
        error: None,
    }
}

// ---------------------------------------------------------------------------
// findPersistedSeatEnv
// ---------------------------------------------------------------------------

/// Source shapes accepted by JS `findPersistedSeatEnv`'s
/// `rosterOrRoot` argument (`seatEnvSource`).
#[derive(Debug, Clone)]
pub enum PersistedSeatEnvSource {
    /// An already-parsed roster.
    Roster(Box<Roster>),
    /// A bare seat-env list (JS `{seatEnvs}` object).
    SeatEnvs(Vec<SeatEnv>),
    /// A project root directory (reads `<root>/ledger/roster.md`).
    Root(PathBuf),
    /// A roster.md file path.
    RosterPath(PathBuf),
    /// Raw roster markdown text.
    RosterText(String),
}

fn seat_envs_of_source(
    source: &PersistedSeatEnvSource,
    home_dir: &Path,
    env: &HashMap<String, String>,
) -> Option<Vec<SeatEnv>> {
    let parse = |text: &str| {
        roster::parse_roster_content_with_env(
            text,
            &roster::ParseRosterOptions {
                include_human: true,
                home_dir: Some(home_dir.to_path_buf()),
                ..Default::default()
            },
            env,
        )
        .seat_envs
    };
    match source {
        PersistedSeatEnvSource::Roster(r) => Some(r.seat_envs.clone()),
        PersistedSeatEnvSource::SeatEnvs(list) => Some(list.clone()),
        PersistedSeatEnvSource::Root(root) => {
            let raw = root.to_string_lossy().to_string();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let roster_path = Path::new(trimmed).join("ledger").join("roster.md");
            if roster_path.exists() {
                let text = std::fs::read_to_string(&roster_path).ok()?;
                return Some(parse(&text));
            }
            let as_path = Path::new(trimmed);
            if as_path.exists() && as_path.is_file() {
                let text = std::fs::read_to_string(as_path).ok()?;
                return Some(parse(&text));
            }
            if trimmed.contains('\n') || trimmed.contains("## ") {
                return Some(parse(trimmed));
            }
            Some(Vec::new())
        }
        PersistedSeatEnvSource::RosterPath(path) => {
            let text = std::fs::read_to_string(path).ok()?;
            Some(parse(&text))
        }
        PersistedSeatEnvSource::RosterText(text) => {
            if text.trim().is_empty() {
                return None;
            }
            Some(parse(text))
        }
    }
}

/// JS `findPersistedSeatEnv(rosterOrRoot, role, {engine, nativeId, homeDir})`:
/// lookup by cleaned name (never `human`); when `engine`/`nativeId`
/// are given they must equal the stored strings exactly (no stale
/// cross-session rows).
pub fn find_persisted_seat_env(
    source: &PersistedSeatEnvSource,
    role: Option<&str>,
    engine: Option<&str>,
    native_id: Option<&str>,
    home_dir: &Path,
    env: &HashMap<String, String>,
) -> Option<SeatEnv> {
    let name = clean_text(role)?;
    if name == "human" {
        return None;
    }
    let seat_envs = seat_envs_of_source(source, home_dir, env)?;
    let hit = seat_envs
        .iter()
        .find(|s| clean_text(Some(&s.name)).as_deref() == Some(name.as_str()))?;
    if let Some(eng) = engine
        && hit.engine != eng
    {
        return None;
    }
    if let Some(nid) = native_id
        && hit.native_id != nid
    {
        return None;
    }
    Some(hit.clone())
}
