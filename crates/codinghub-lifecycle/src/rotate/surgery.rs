//! Surgery tooling: profile env specs, launch-command rewriting,
//! stop-old/capture-new, in-place `/new`, the surgery body and
//! old-session cleanup gates (rotate.mjs:206-802, 1706-2693,
//! 2711-4902).

use super::*;
use codinghub_engines::MailInjectPlan;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Bundled engine spec subset (engines.mjs `loadEngines` compiled view)
// ---------------------------------------------------------------------------

/// Session-arg shape (JS `getSessionArgSpec` result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionArgSpec {
    /// `flag` or `subcommand`.
    pub kind: String,
    /// Flag token (kind=`flag`).
    pub flag: Option<String>,
    /// Subcommand word (kind=`subcommand`).
    pub word: Option<String>,
    /// Flag aliases.
    pub aliases: Vec<String>,
    /// Subcommand value flags (kind=`subcommand`).
    pub value_flags: Vec<String>,
}

/// Rotate spec subset (JS `getRotateSpec(engine)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RotateSpec {
    /// Whether in-place `/new` is supported.
    pub supports_in_place_new: bool,
    /// `/new` command text.
    pub new_session_command: String,
    /// Post-`/new` command template (with `{effort}`).
    pub post_new_command_template: String,
    /// New-id source label.
    pub new_id_source: String,
    /// Screen regex for the new id.
    pub new_id_screen_regex: String,
    /// Whether effort is screen-observable.
    pub effort_observable: bool,
    /// Whether omp config.yml must be preserved.
    pub preserve_config_yml: bool,
}

/// Compiled engine spec subset rotate.mjs reads through
/// `getEngineSpec` / `getRotateSpec` / `getSessionArgSpec`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RotateEngineSpec {
    /// Engine id.
    pub id: String,
    /// Seat capability.
    pub seat: bool,
    /// Kind (`herdrNative` / `customShell` / ...).
    pub kind: Option<String>,
    /// herdr agent name.
    pub hc_agent: Option<String>,
    /// herdr agent aliases.
    pub hc_agent_aliases: Vec<String>,
    /// argv match regex pattern.
    pub match_argv: Option<String>,
    /// argv id regex pattern.
    pub argv_id_regex: Option<String>,
    /// Binary name.
    pub binary: String,
    /// Full-access flags (compiled/diffed like JS `loadEngines`).
    pub full_access_flags: Vec<String>,
    /// Pane launcher script name.
    pub pane_launcher: Option<String>,
    /// Session-arg spec.
    pub session_arg: Option<SessionArgSpec>,
    /// Expanded launch tokens, standard tier.
    pub launch_standard: Vec<String>,
    /// Expanded launch tokens, full-access tier.
    pub launch_full_access: Vec<String>,
    /// Expanded resume tokens, standard tier.
    pub resume_standard: Option<Vec<String>>,
    /// Expanded resume tokens, full-access tier.
    pub resume_full_access: Option<Vec<String>>,
    /// Disable-native-subagent flags.
    pub disable_native_flags: Vec<String>,
    /// Screen idle patterns.
    pub screen_idle: Vec<String>,
    /// Screen tail lines for idle matching.
    pub screen_tail_lines: i64,
    /// Session store raw object.
    pub session_store: Option<Value>,
    /// Rotate spec.
    pub rotate: Option<RotateSpec>,
    /// CLI launch-prompt spec (`[engine.launchPrompt]`, D-153).
    pub launch_prompt: codinghub_engines::LaunchPromptSpec,
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .collect(),
        _ => Vec::new(),
    }
}

fn expand_template_tokens(tpl: Option<&Value>, binary: &str, fa_flags: &[String]) -> Option<Vec<String>> {
    let tpl = tpl.and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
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
    if let Some(b) = spec.get("binary").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        return b.trim().to_string();
    }
    for key in [
        ("launchCmd", "standard"),
        ("resumeCmd", "standard"),
        ("launchCmd", "fullAccess"),
        ("resumeCmd", "fullAccess"),
    ] {
        if let Some(cand) = spec.pointer(&format!("/{}/{}", key.0, key.1)).and_then(Value::as_str)
            && let Some(first) = cand.split_whitespace().next()
                && !first.starts_with('{') {
                    return first.to_string();
                }
    }
    id.to_string()
}

fn normalize_session_arg(raw: Option<&Value>, resume_std: &Option<Vec<String>>) -> Option<SessionArgSpec> {
    if let Some(sa) = raw.filter(|v| v.is_object()) {
        let kind = sa.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "subcommand" {
            let word = sa
                .get("word")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("resume")
                .to_string();
            return Some(SessionArgSpec {
                kind: "subcommand".to_string(),
                flag: None,
                word: Some(word),
                aliases: Vec::new(),
                value_flags: str_list(sa.get("valueFlags")),
            });
        }
        if kind == "flag" || sa.get("flag").and_then(Value::as_str).is_some() {
            let flag = sa
                .get("flag")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(flag) = flag {
                return Some(SessionArgSpec {
                    kind: "flag".to_string(),
                    flag: Some(flag),
                    word: None,
                    aliases: str_list(sa.get("aliases")),
                    value_flags: Vec::new(),
                });
            }
            return None;
        }
    }
    if let Some(toks) = resume_std
        && let Some(idx) = toks.iter().position(|t| t.contains("{id}"))
            && idx >= 1 {
                let prev = &toks[idx - 1];
                if prev.starts_with('-') {
                    return Some(SessionArgSpec {
                        kind: "flag".to_string(),
                        flag: Some(prev.clone()),
                        word: None,
                        aliases: Vec::new(),
                        value_flags: Vec::new(),
                    });
                }
                return Some(SessionArgSpec {
                    kind: "subcommand".to_string(),
                    flag: None,
                    word: Some(prev.clone()),
                    aliases: Vec::new(),
                    value_flags: Vec::new(),
                });
            }
    None
}

fn strip_placeholder_session_tokens(toks: &[String], spec: &Option<SessionArgSpec>) -> Vec<String> {
    let (flags, sub_word): (Vec<String>, Option<String>) = match spec {
        Some(s) if s.kind == "flag" => {
            let mut f = vec![s.flag.clone().unwrap_or_default()];
            f.extend(s.aliases.iter().cloned());
            (f.into_iter().filter(|x| !x.is_empty()).collect(), None)
        }
        Some(s) if s.kind == "subcommand" => {
            (Vec::new(), Some(s.word.clone().unwrap_or_else(|| "resume".to_string())))
        }
        _ => (Vec::new(), None),
    };
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let tok = &toks[i];
        if tok.contains("{id}") {
            i += 1;
            continue;
        }
        if let Some(word) = &sub_word
            && tok == word {
                i += 1;
                continue;
            }
        if let Some(hit) = flags.iter().find(|f| tok.as_str() == f.as_str() || tok.starts_with(&format!("{f}="))) {
            if tok == hit && i + 1 < toks.len() && toks[i + 1].contains("{id}") {
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push(tok.clone());
        i += 1;
    }
    out
}

fn diff_flag_tokens(std_toks: &[String], fa_toks: &[String]) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for t in std_toks {
        *counts.entry(t.clone()).or_default() += 1;
    }
    let mut diff = Vec::new();
    for t in fa_toks {
        match counts.get_mut(t) {
            Some(c) if *c > 0 => *c -= 1,
            _ => diff.push(t.clone()),
        }
    }
    diff
}

fn build_rotate_engine_specs() -> BTreeMap<String, RotateEngineSpec> {
    let mut out = BTreeMap::new();
    for (id, spec) in bundled_engines() {
        let binary = infer_binary(&id, &spec);
        let has_explicit_fa = spec.get("fullAccessFlags").and_then(Value::as_array).is_some();
        let mut fa_flags = if has_explicit_fa {
            str_list(spec.get("fullAccessFlags"))
        } else {
            Vec::new()
        };
        let resume_std = expand_template_tokens(
            spec.pointer("/resumeCmd/standard"),
            &binary,
            &fa_flags,
        );
        let resume_fa = expand_template_tokens(
            spec.pointer("/resumeCmd/fullAccess"),
            &binary,
            &fa_flags,
        );
        let session_arg = normalize_session_arg(spec.get("sessionArg"), &resume_std);
        let raw_launch_std = expand_template_tokens(
            spec.pointer("/launchCmd/standard"),
            &binary,
            &fa_flags,
        );
        let raw_launch_fa = expand_template_tokens(
            spec.pointer("/launchCmd/fullAccess"),
            &binary,
            &fa_flags,
        );
        let launch_std = raw_launch_std.clone().unwrap_or_else(|| {
            resume_std
                .as_ref()
                .map(|t| strip_placeholder_session_tokens(t, &session_arg))
                .unwrap_or_else(|| vec![binary.clone()])
        });
        let launch_fa = raw_launch_fa.clone().unwrap_or_else(|| {
            resume_fa
                .as_ref()
                .map(|t| strip_placeholder_session_tokens(t, &session_arg))
                .unwrap_or_else(|| {
                    let mut v = vec![binary.clone()];
                    v.extend(fa_flags.iter().cloned());
                    v
                })
        });
        if !has_explicit_fa {
            fa_flags = diff_flag_tokens(&launch_std, &launch_fa);
        }
        let launch_standard = if launch_std.is_empty() {
            vec![binary.clone()]
        } else {
            launch_std
        };
        let launch_full_access = if launch_fa.is_empty() {
            if fa_flags.is_empty() {
                vec![binary.clone()]
            } else {
                let mut v = vec![binary.clone()];
                v.extend(fa_flags.iter().cloned());
                v
            }
        } else {
            launch_fa
        };
        let rotate = spec.get("rotate").filter(|v| v.is_object()).map(|r| RotateSpec {
            supports_in_place_new: r.get("supportsInPlaceNew") == Some(&Value::Bool(true)),
            new_session_command: r
                .get("newSessionCommand")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            post_new_command_template: r
                .get("postNewCommandTemplate")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            new_id_source: r
                .get("newIdSource")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            new_id_screen_regex: r
                .get("newIdScreenRegex")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            effort_observable: r.get("effortObservable") == Some(&Value::Bool(true)),
            preserve_config_yml: r.get("preserveConfigYml") == Some(&Value::Bool(true)),
        });
        let screen_idle = spec
            .pointer("/screenRules/idle")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let screen_tail_lines = spec
            .pointer("/screenRules/tailLines")
            .and_then(Value::as_i64)
            .filter(|v| *v != 0)
            .unwrap_or(35);
        out.insert(
            id.clone(),
            RotateEngineSpec {
                id: id.clone(),
                seat: spec.get("seat") == Some(&Value::Bool(true)),
                kind: spec.get("kind").and_then(Value::as_str).map(str::to_string),
                hc_agent: spec.get("hcAgent").and_then(Value::as_str).map(str::to_string),
                hc_agent_aliases: str_list(spec.get("hcAgentAliases")),
                match_argv: spec.get("matchArgv").and_then(Value::as_str).map(str::to_string),
                argv_id_regex: spec
                    .get("argvIdRegex")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                binary,
                full_access_flags: fa_flags,
                pane_launcher: spec
                    .get("paneLauncher")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                session_arg,
                launch_standard,
                launch_full_access,
                resume_standard: resume_std,
                resume_full_access: resume_fa,
                disable_native_flags: str_list(spec.pointer("/subcli/disableNativeSubagentFlags")),
                screen_idle,
                screen_tail_lines,
                session_store: spec.get("sessionStore").cloned(),
                rotate,
                launch_prompt: codinghub_engines::parse_launch_prompt_spec(&spec),
            },
        );
    }
    out
}

/// Hot-reload cache for rotate engine specs (C1475 §4.6): keyed by
/// the active `engines.json` path + size + mtime stamp (the same
/// key `seat_env` uses), so an edited registry is picked up at
/// runtime instead of serving the process-start snapshot forever.
/// Each reload leaks its map so outstanding `&'static` references
/// stay valid (mirrors `seat_env::try_load_engine_specs`).
type RotateEngineSpecsCache =
    Option<(Option<(String, u64, u128)>, &'static BTreeMap<String, RotateEngineSpec>)>;
static ROTATE_ENGINE_SPECS_CACHE: Mutex<RotateEngineSpecsCache> = Mutex::new(None);

fn rotate_engines_stamp() -> Option<(String, u64, u128)> {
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

/// Compiled bundled engine specs for rotate (JS `loadEngines` view).
pub fn load_rotate_engine_specs() -> &'static BTreeMap<String, RotateEngineSpec> {
    // C1464 §9: a corrupt on-disk `engines.json` errors loudly here
    // too — never a silent bundled-snapshot fallback.
    if let Err(e) = crate::seat_env::try_load_engine_specs() {
        panic!("engines.json corrupt: {e}");
    }
    let stamp = rotate_engines_stamp();
    {
        let guard = ROTATE_ENGINE_SPECS_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, specs)) = guard.as_ref()
            && cached_stamp == &stamp
        {
            return specs;
        }
    }
    let specs: &'static BTreeMap<String, RotateEngineSpec> =
        Box::leak(Box::new(build_rotate_engine_specs()));
    let mut guard = ROTATE_ENGINE_SPECS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some((stamp, specs));
    specs
}

/// JS `getEngineSpec(engine)` over the bundled catalog.
pub fn get_engine_spec(engine: &str) -> Option<&'static RotateEngineSpec> {
    if engine.is_empty() {
        return None;
    }
    load_rotate_engine_specs().get(engine)
}

/// JS `getRotateSpec(engine)`.
pub fn get_rotate_spec(engine: &str) -> Option<RotateSpec> {
    get_engine_spec(engine).and_then(|s| s.rotate.clone())
}

/// JS `getSessionArgSpec(engine)`.
pub fn get_session_arg_spec(engine: &str) -> Option<SessionArgSpec> {
    get_engine_spec(engine).and_then(|s| s.session_arg.clone())
}

// ---------------------------------------------------------------------------
// Disable-native-subagent flag algebra (engines.mjs helpers rotate uses)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn format_disable_flag_shell_token(tok: &str) -> String {
    if tok.is_empty() {
        "''".to_string()
    } else if regex::Regex::new(r"^[A-Za-z0-9_.,=:/@-]+$")
        .map(|re| re.is_match(tok))
        .unwrap_or(false)
    {
        tok.to_string()
    } else {
        shell_single_quote(tok)
    }
}

fn group_flag_units(flags: &[String]) -> Vec<Vec<String>> {
    let mut units: Vec<Vec<String>> = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        let tok = &flags[i];
        if tok.starts_with('-') && !tok.contains('=') {
            let mut unit = vec![tok.clone()];
            let mut j = i + 1;
            while j < flags.len() && !flags[j].starts_with('-') {
                unit.push(flags[j].clone());
                j += 1;
            }
            units.push(unit);
            i = j;
        } else {
            units.push(vec![tok.clone()]);
            i += 1;
        }
    }
    units
}

fn match_unit_at(tokens: &[String], idx: usize, unit: &[String]) -> usize {
    if idx + unit.len() <= tokens.len() && unit.iter().enumerate().all(|(k, u)| &tokens[idx + k] == u) {
        return unit.len();
    }
    if unit.len() == 1
        && let Some(eq) = unit[0].find('=') {
            let (f, v) = (&unit[0][..eq], &unit[0][eq + 1..]);
            if idx + 1 < tokens.len() && tokens[idx] == f && tokens[idx + 1] == v {
                return 2;
            }
            if f == "--disallowedTools"
                && idx + 2 < tokens.len()
                && tokens[idx] == f
                && tokens[idx + 1] == "Agent"
                && tokens[idx + 2] == "Task"
            {
                return 3;
            }
        }
    if unit.len() == 2 && unit[0].starts_with('-') && !unit[0].contains('=')
        && idx < tokens.len() && tokens[idx] == format!("{}={}", unit[0], unit[1]) {
            return 1;
        }
    0
}

fn has_flag_unit(tokens: &[String], unit: &[String]) -> bool {
    tokens
        .iter()
        .enumerate()
        .any(|(i, _)| match_unit_at(tokens, i, unit) > 0)
}

fn disable_native_subagent_flags(engine: &str) -> Vec<String> {
    get_engine_spec(engine)
        .map(|s| s.disable_native_flags.clone())
        .unwrap_or_default()
}

/// JS `stripDisableNativeSubagentFlags(engine, tokens)` (array form;
/// `engine="*"` strips every catalog engine's flags).
pub fn strip_disable_native_subagent_flags(engine: &str, tokens: &[String]) -> Vec<String> {
    let engines: Vec<String> = if engine != "*" && !engine.is_empty() {
        vec![engine.to_string()]
    } else {
        load_rotate_engine_specs().keys().cloned().collect()
    };
    let mut units: Vec<Vec<String>> = Vec::new();
    for eng in &engines {
        units.extend(group_flag_units(&disable_native_subagent_flags(eng)));
    }
    if units.is_empty() {
        return tokens.to_vec();
    }
    let mut out: Vec<String> = Vec::new();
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

/// JS `appendDisableNativeSubagentFlags(engine, tokens, enabled=true)`
/// (array form).
pub fn append_disable_native_subagent_flags(
    engine: &str,
    tokens: &[String],
    enabled: bool,
) -> Vec<String> {
    if !enabled {
        return tokens.to_vec();
    }
    let flags = disable_native_subagent_flags(engine);
    if flags.is_empty() {
        return tokens.to_vec();
    }
    let mut out: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
    for unit in group_flag_units(&flags) {
        if !has_flag_unit(&out, &unit) {
            out.extend(unit);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Offline profile env spec + implicit seat profile (rotate.mjs:285-375)
// ---------------------------------------------------------------------------

/// Offline profile env spec (JS `{env, unsetEnv}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfflineProfileEnvSpec {
    /// Env assignments.
    pub env: BTreeMap<String, String>,
    /// Unset variable names, in order.
    pub unset_env: Vec<String>,
}

/// JS `buildOfflineProfileEnvSpec(engine, kind, accountHome)`
/// (rotate.mjs:285).
pub fn build_offline_profile_env_spec(
    engine: &str,
    kind: &str,
    account_home: Option<&str>,
) -> OfflineProfileEnvSpec {
    let eng = normalize_engine_for_profile_match(engine);
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut unset_env: Vec<String> = Vec::new();
    if let Some(bypass) = engine_shim_bypass_var(&eng) {
        env.insert(bypass.to_string(), "1".to_string());
    }
    if kind == "native" {
        for v in ALL_NON_AGY_CONFIG_DIR_VARS {
            unset_env.push(v.to_string());
        }
    } else {
        let dir_var = engine_config_dir_env_var(&eng);
        if let (Some(var), Some(home)) = (dir_var, account_home.filter(|s| !s.is_empty())) {
            env.insert(var.to_string(), home.to_string());
        }
        if eng != "agy" {
            for v in ALL_NON_AGY_CONFIG_DIR_VARS {
                if Some(*v) != dir_var {
                    unset_env.push(v.to_string());
                }
            }
        }
    }
    OfflineProfileEnvSpec { env, unset_env }
}

/// Resolved target profile (JS profile objects across rotate).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedProfile {
    /// Whether resolution succeeded.
    pub ok: bool,
    /// Kind (`native`/`account_home`/`api_replica`/`instance`).
    pub kind: String,
    /// Account home directory.
    pub account_home: Option<String>,
    /// Instance dir (instance kind only).
    pub instance_dir: Option<String>,
    /// Env assignments.
    pub env: BTreeMap<String, String>,
    /// Unset variables.
    pub unset_env: Vec<String>,
    /// Failure code (`profile_not_found` / ...).
    pub code: Option<String>,
    /// Failure error text.
    pub error: Option<String>,
    /// Requested profile id (failure echo).
    pub profile: Option<String>,
    /// Requested engine (failure echo).
    pub engine: Option<String>,
}

impl ResolvedProfile {
    /// Failure outcome.
    pub fn fail(code: &str, error: String, profile: &str, engine: &str) -> Self {
        Self {
            ok: false,
            code: Some(code.to_string()),
            error: Some(error),
            profile: Some(profile.to_string()),
            engine: Some(engine.to_string()),
            ..Default::default()
        }
    }
}

/// Implicit-profile parameters (JS `resolveImplicitSeatProfile` opts).
#[derive(Clone, Default)]
pub struct ImplicitSeatProfileParams {
    /// Engine.
    pub engine: String,
    /// Launch engine (default: engine).
    pub launch_engine: Option<String>,
    /// Cross-engine flag.
    pub cross_engine: bool,
    /// Explicit profile text.
    pub explicit_profile: String,
    /// Terminal labels.
    pub labels: BTreeMap<String, String>,
    /// Proc-derived config dir.
    pub proc_config_dir: Option<String>,
    /// Persisted seat-env row.
    pub persisted_seat_env: Option<codinghub_project::roster::SeatEnv>,
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Dir-exists probe override.
    pub dir_exists: Option<StrBoolFn>,
    /// Environment map (for seat-env resolution parity).
    pub env: HashMap<String, String>,
}

/// Implicit-profile outcome (JS return object).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImplicitSeatProfileOutcome {
    /// Whether resolution is acceptable.
    pub ok: bool,
    /// Failure code.
    pub code: Option<String>,
    /// Account home (success-with-profile / failure echo).
    pub account_home: Option<String>,
    /// Failure reason.
    pub reason: Option<String>,
    /// Resolved profile, when matched.
    pub profile: Option<ResolvedProfile>,
}

fn is_existing_directory_str(dir: &str) -> bool {
    !dir.is_empty() && Path::new(dir).is_dir()
}

/// JS `terminalUsesIsolatedInstance(g)` (internal, rotate.mjs:316).
pub fn terminal_uses_isolated_instance(g: &RotateTermObs) -> bool {
    if g.error {
        return false;
    }
    resolve_instance_script(&g.labels, &g.fg_argv, &g.argv).is_some()
}

/// JS `resolveImplicitSeatProfile({...})` (rotate.mjs:327).
pub fn resolve_implicit_seat_profile(
    params: &ImplicitSeatProfileParams,
) -> ImplicitSeatProfileOutcome {
    let explicit = params.explicit_profile.trim();
    let launch_engine = params
        .launch_engine
        .clone()
        .unwrap_or_else(|| params.engine.clone());
    if params.cross_engine || launch_engine != params.engine || !explicit.is_empty() {
        return ImplicitSeatProfileOutcome {
            ok: true,
            ..Default::default()
        };
    }
    let eng = params.engine.trim().to_string();
    if !IMPLICIT_SEAT_PROFILE_ENGINES.contains(&eng.as_str()) {
        return ImplicitSeatProfileOutcome {
            ok: true,
            ..Default::default()
        };
    }
    let home = params
        .host_home
        .clone()
        .unwrap_or_else(|| effective_host_home(None, &params.env));
    let account_home = crate::seat_env::resolve_seat_account_home(
        &crate::seat_env::ResolveSeatAccountHomeParams {
            engine: Some(eng.clone()),
            labels: params.labels.clone(),
            proc_config_dir: params.proc_config_dir.clone(),
            persisted_seat_env: params.persisted_seat_env.clone(),
            isolated: false,
            host_home: Some(home),
        },
    );
    let Some(account_home) = account_home.filter(|s| !s.is_empty()) else {
        return ImplicitSeatProfileOutcome {
            ok: true,
            ..Default::default()
        };
    };
    let exists = match &params.dir_exists {
        Some(f) => f(&account_home),
        None => is_existing_directory_str(&account_home),
    };
    if !exists {
        return ImplicitSeatProfileOutcome {
            ok: false,
            code: Some("account_home_missing".to_string()),
            account_home: Some(account_home.clone()),
            reason: Some(format!("席位独立账号目录缺失或不是目录：{account_home}")),
            profile: None,
        };
    }
    let trimmed = account_home.trim_end_matches(['/', '\\']);
    let base = Path::new(trimmed)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let kind = if base == "account-api" {
        "api_replica"
    } else {
        "account_home"
    };
    let spec = build_offline_profile_env_spec(&eng, kind, Some(&account_home));
    ImplicitSeatProfileOutcome {
        ok: true,
        account_home: Some(account_home.clone()),
        profile: Some(ResolvedProfile {
            ok: true,
            kind: kind.to_string(),
            account_home: Some(account_home),
            instance_dir: None,
            env: spec.env,
            unset_env: spec.unset_env,
            ..Default::default()
        }),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// agy host helpers (rotate.mjs:623-802)
// ---------------------------------------------------------------------------

/// JS `hasHostAgyFileToken(hostHome)` (rotate.mjs:643) with explicit
/// host home (mirrors `revive::has_host_agy_file_token`).
pub fn has_host_agy_file_token(host_home: &Path) -> bool {
    crate::revive::has_host_agy_file_token(host_home)
}

/// JS `hasHostAgyFileToken(hostHome=null)` default-home form.
pub fn has_host_agy_file_token_default(env: &HashMap<String, String>) -> bool {
    has_host_agy_file_token(&effective_host_home(None, env))
}

/// agy-default-home parameters (JS `readAgyDefaultHome` opts).
#[derive(Debug, Clone, Default)]
pub struct ReadAgyDefaultHomeParams {
    /// Data dir override.
    pub data_dir: Option<PathBuf>,
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Environment map.
    pub env: HashMap<String, String>,
}

/// JS `readAgyDefaultHome({dataDir, hostHome})` (rotate.mjs:662):
/// first line of the pointer file, only when absolute + existing dir.
pub fn read_agy_default_home(params: &ReadAgyDefaultHomeParams) -> Option<PathBuf> {
    let home = effective_host_home(params.host_home.as_deref(), &params.env);
    let dir = params
        .data_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            params
                .env
                .get("AGENT_PANEL_DATA_DIR")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| home.join(".agent-panel"));
    let text = std::fs::read_to_string(dir.join(AGY_DEFAULT_HOME_POINTER)).ok()?;
    let first = text.lines().next().unwrap_or("").trim().to_string();
    if first.is_empty() || !Path::new(&first).is_absolute() {
        return None;
    }
    let p = PathBuf::from(&first);
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

fn same_home_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let ra = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let rb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ra == rb || ra == b || a == rb
}

/// Deploy-shims-dir parameters (JS `resolveDeployShimsDir` opts).
#[derive(Debug, Clone, Default)]
pub struct ResolveDeployShimsParams {
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Environment map.
    pub env: HashMap<String, String>,
    /// Self script path (beside-scripts candidate).
    pub self_path: Option<PathBuf>,
}

/// JS `resolveDeployShimsDir({...})` (rotate.mjs:688).
pub fn resolve_deploy_shims_dir(params: &ResolveDeployShimsParams) -> PathBuf {
    let explicit = params
        .env
        .get("CODINGHUB_DEPLOY_SHIMS_DIR")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !explicit.is_empty() {
        return PathBuf::from(explicit);
    }
    if let Some(self_path) = &params.self_path
        && let Some(scripts_dir) = self_path.parent()
            && let Some(root) = scripts_dir.parent() {
                let beside = root.join("shims");
                if beside.exists() {
                    return beside;
                }
            }
    let prefix = params
        .env
        .get("CODINGHUB_PREFIX")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !prefix.is_empty() {
        return PathBuf::from(prefix)
            .join("share")
            .join("codinghub")
            .join("shims");
    }
    let home = params
        .host_home
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            let h = params
                .env
                .get("HOME")
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if h.is_empty() {
                host_homedir()
            } else {
                PathBuf::from(h)
            }
        });
    home.join(".local").join("share").join("codinghub").join("shims")
}

/// Prepend-shims parameters (JS `prependShimsPath` opts).
#[derive(Debug, Clone, Default)]
pub struct PrependShimsParams {
    /// Explicit shims dir (`Some("")` = explicitly none, JS parity).
    pub shims_dir: Option<String>,
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Environment map.
    pub env: HashMap<String, String>,
    /// Self script path for deploy-shims resolution.
    pub self_path: Option<PathBuf>,
}

/// JS `prependShimsPath(cmd, opts)` (rotate.mjs:708).
pub fn prepend_shims_path(cmd: &str, params: &PrependShimsParams) -> String {
    let dir: String = match &params.shims_dir {
        Some(d) => d.trim().to_string(),
        None => {
            let cand = resolve_deploy_shims_dir(&ResolveDeployShimsParams {
                host_home: params.host_home.clone(),
                env: params.env.clone(),
                self_path: params.self_path.clone(),
            });
            if cand.is_dir() {
                cand.to_string_lossy().to_string()
            } else {
                String::new()
            }
        }
    };
    if dir.is_empty() {
        return cmd.to_string();
    }
    format!("PATH={}:$PATH {cmd}", shell_single_quote(&dir))
}

/// Host-account-environment parameters (JS `applyHostAccountEnvironment` opts).
#[derive(Debug, Clone, Default)]
pub struct ApplyHostAccountParams {
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Explicit shims dir.
    pub shims_dir: Option<String>,
    /// agy default home override: outer `None` = read pointer file,
    /// `Some(None)` = explicit null (never read), `Some(Some(p))` =
    /// explicit pointer.
    pub agy_default_home: Option<Option<PathBuf>>,
    /// Environment map.
    pub env: HashMap<String, String>,
    /// Self script path.
    pub self_path: Option<PathBuf>,
}

/// JS `applyHostAccountEnvironment(cmd, engine, opts)` (rotate.mjs:728).
pub fn apply_host_account_environment(
    cmd: &str,
    engine: &str,
    params: &ApplyHostAccountParams,
) -> String {
    if engine == "agy" {
        let host = effective_host_home(params.host_home.as_deref(), &params.env);
        let pointer: Option<PathBuf> = match &params.agy_default_home {
            Some(v) => v.clone(),
            None => read_agy_default_home(&ReadAgyDefaultHomeParams {
                data_dir: None,
                host_home: Some(host.clone()),
                env: params.env.clone(),
            }),
        };
        if let Some(pointer) = &pointer
            && !same_home_dir(pointer, &host) {
                let rebuilt = rebuild_agy_launch_command(cmd, Some(&pointer.to_string_lossy()), Some(&host));
                if rebuilt != cmd {
                    return rebuilt;
                }
            }
        if has_host_agy_file_token(&host) {
            return rebuild_agy_launch_command(cmd, Some(&host.to_string_lossy()), Some(&host));
        }
        return prepend_shims_path(
            cmd,
            &PrependShimsParams {
                shims_dir: params.shims_dir.clone(),
                host_home: Some(host),
                env: params.env.clone(),
                self_path: params.self_path.clone(),
            },
        );
    }
    if matches!(engine, "claude" | "codex" | "kimi" | "grok") {
        return prepend_shims_path(
            cmd,
            &PrependShimsParams {
                shims_dir: params.shims_dir.clone(),
                host_home: params.host_home.clone(),
                env: params.env.clone(),
                self_path: params.self_path.clone(),
            },
        );
    }
    cmd.to_string()
}

/// JS `wrapClaudeNoSuggestionCommand(cmd)` (rotate.mjs:748).
pub fn wrap_claude_no_suggestion_command(cmd: &str) -> String {
    format!("{CLAUDE_SUGGESTION_ENV_ASSIGN} {cmd} {CLAUDE_SUGGESTION_SETTINGS_ARGS}")
}

/// JS `prefixClaudeNoSuggestionCommand(cmd)` (rotate.mjs:753).
pub fn prefix_claude_no_suggestion_command(cmd: &str) -> String {
    format!("{CLAUDE_SUGGESTION_ENV_ASSIGN} {cmd}")
}

fn agy_sub_env_prefix(agy_home: &str) -> String {
    format!(
        "env HOME={} AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=disabled: AGY_CLI_DISABLE_AUTO_UPDATE=true",
        shell_single_quote(agy_home)
    )
}

/// JS `rebuildAgyLaunchCommand(cmd, agyHome, hostHome)` (rotate.mjs:765).
pub fn rebuild_agy_launch_command(cmd: &str, agy_home: Option<&str>, host_home: Option<&Path>) -> String {
    let Some(label) = agy_home.map(str::trim).filter(|s| !s.is_empty()) else {
        return cmd.to_string();
    };
    let host = host_home.map(Path::to_path_buf).unwrap_or_else(host_homedir);
    let is_host = same_home_dir(Path::new(label), &host);
    if !is_host {
        return format!("{} {cmd}", agy_sub_env_prefix(label));
    }
    if has_host_agy_file_token(&host) {
        format!("{AGY_HOST_FILE_TOKEN_ENV_PREFIX} {cmd}")
    } else {
        format!("{AGY_HOST_ENV_PREFIX} {cmd}")
    }
}

fn non_agy_unset_list(extra: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for v in extra.iter().cloned().chain(NON_AGY_SANITIZE_ENV_VARS.iter().map(|s| s.to_string())) {
        if v.trim().is_empty() || !seen.insert(v.clone()) {
            continue;
        }
        out.push(v.clone());
    }
    out
}

fn non_agy_env_prefix(extra_unset: &[String], assignments: &[String]) -> String {
    let flags: Vec<String> = non_agy_unset_list(extra_unset)
        .iter()
        .map(|v| format!("-u {v}"))
        .collect();
    let assigns: Vec<String> = assignments
        .iter()
        .filter(|v| !v.trim().is_empty())
        .cloned()
        .collect();
    let mut parts = flags;
    parts.extend(assigns);
    format!("env {}", parts.join(" "))
}

/// JS `insertEnvAssignmentsAfterUnsets(cmd, envObj)` (internal,
/// rotate.mjs:270).
pub fn insert_env_assignments_after_unsets(cmd: &str, env_obj: &BTreeMap<String, String>) -> String {
    let entries: Vec<String> = env_obj
        .iter()
        .map(|(k, v)| format!("{k}={}", shell_single_quote(v)))
        .collect();
    if entries.is_empty() {
        return cmd.to_string();
    }
    let Ok(re) = regex::Regex::new(r"(^|\s)env((?:\s+-u\s+[A-Za-z_][A-Za-z0-9_]*)+)\s") else {
        return format!("{} {cmd}", entries.join(" "));
    };
    let Some(m) = re.find(cmd) else {
        return format!("{} {cmd}", entries.join(" "));
    };
    let insert_at = m.end();
    // JS regex match includes the trailing single whitespace; the
    // insertion lands right after it with entries + one space.
    format!(
        "{}{} {}",
        &cmd[..insert_at],
        entries.join(" "),
        &cmd[insert_at..]
    )
}

/// JS `crossEngineLaunchPrefix(targetEngine, hostHome, _profileHome)`
/// (rotate.mjs:782). The third JS parameter is intentionally unused.
pub fn cross_engine_launch_prefix(target_engine: &str, host_home: Option<&Path>) -> String {
    let home = host_home.map(Path::to_path_buf).unwrap_or_else(host_homedir);
    let flags: Vec<String> = non_agy_unset_list(&[
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
    ])
    .iter()
    .map(|v| format!("-u {v}"))
    .collect();
    let mut parts = flags;
    parts.push(format!("HOME={}", shell_single_quote(&home.to_string_lossy())));
    parts.push("DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus".to_string());
    if target_engine == "claude" {
        parts.push(CLAUDE_SUGGESTION_ENV_ASSIGN.to_string());
    }
    format!("env {}", parts.join(" "))
}

// ---------------------------------------------------------------------------
// Session args + instance script + run-session rewrite (rotate.mjs:1734-1898)
// ---------------------------------------------------------------------------

/// JS `stripSessionArgs(engine, tokens)` (rotate.mjs:1734).
pub fn strip_session_args(engine: &str, tokens: &[String]) -> Vec<String> {
    let toks: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
    let shape = get_session_arg_spec(engine);
    let all_flags = all_session_flags();
    let subcommand_value_flags: HashSet<String> = shape
        .as_ref()
        .filter(|s| s.kind == "subcommand")
        .map(|s| s.value_flags.iter().cloned().collect())
        .unwrap_or_default();
    let sub_word: Option<String> = shape
        .as_ref()
        .filter(|s| s.kind == "subcommand")
        .map(|s| s.word.clone().unwrap_or_else(|| "resume".to_string()));
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let tok = &toks[i];
        if let Some(flag_hit) = all_flags
            .iter()
            .find(|f| tok.as_str() == f.as_str() || tok.starts_with(&format!("{f}=")))
        {
            if tok == flag_hit {
                i += 1; // skip the separated value too
            }
            i += 1;
            continue;
        }
        if let Some(word) = &sub_word
            && tok == word {
                let mut j = i + 1;
                let mut dropped_id = false;
                while j < toks.len() {
                    let t2 = &toks[j];
                    if t2.starts_with('-') {
                        out.push(t2.clone());
                        j += 1;
                        if subcommand_value_flags.contains(t2) && j < toks.len() {
                            out.push(toks[j].clone());
                            j += 1;
                        }
                        continue;
                    }
                    if !dropped_id {
                        dropped_id = true;
                        j += 1;
                        continue;
                    }
                    out.push(t2.clone());
                    j += 1;
                }
                i = j;
                continue;
            }
        out.push(tok.clone());
        i += 1;
    }
    out
}

/// JS `sessionArgsFor(engine, nativeId)` (rotate.mjs:1773).
pub fn session_args_for(engine: &str, native_id: &str) -> Vec<String> {
    match get_session_arg_spec(engine) {
        Some(shape) if shape.kind == "subcommand" => vec![
            shape.word.unwrap_or_else(|| "resume".to_string()),
            native_id.to_string(),
        ],
        Some(shape) => vec![
            shape.flag.unwrap_or_else(|| "--resume".to_string()),
            native_id.to_string(),
        ],
        None => vec!["--resume".to_string(), native_id.to_string()],
    }
}

/// JS `resolveInstanceScript(labels, fgArgv, argv)` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceScript {
    /// run-session.sh path.
    pub script_path: PathBuf,
    /// Instance dir.
    pub instance_dir: PathBuf,
}

/// JS `resolveInstanceScript(labels, fgArgv, argv='')` (rotate.mjs:1820).
pub fn resolve_instance_script(
    labels: &BTreeMap<String, String>,
    fg_argv: &str,
    argv: &str,
) -> Option<InstanceScript> {
    let inst_dir = labels
        .get("agent_panel.instance_dir")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !inst_dir.is_empty() {
        let script_path = Path::new(&inst_dir).join("run-session.sh");
        if script_path.exists() {
            return Some(InstanceScript {
                script_path,
                instance_dir: PathBuf::from(inst_dir),
            });
        }
    }
    let haystack = format!("{fg_argv} {argv}");
    let re = regex::Regex::new(r#"(/[^\s'"]+run-session\.sh)\b"#);
    if let Ok(re) = re
        && let Some(caps) = re.captures(&haystack) {
            let candidate = &caps[1];
            let p = PathBuf::from(candidate);
            if p.exists() {
                let instance_dir = p
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                return Some(InstanceScript {
                    script_path: p,
                    instance_dir,
                });
            }
        }
    None
}

/// Rewrite outcome (JS `{ok, reason?}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RewriteScriptOutcome {
    /// Whether the rewrite succeeded.
    pub ok: bool,
    /// Failure reason.
    pub reason: Option<String>,
}

fn is_launcher_token_match(tok: &str, launcher_name: &str, launcher_path: &Path) -> bool {
    if tok.is_empty() || launcher_name.is_empty() {
        return false;
    }
    let base = Path::new(launcher_name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| launcher_name.to_string());
    let tok_base = Path::new(tok)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    tok == launcher_path.to_string_lossy()
        || tok == launcher_name
        || tok_base == base
        || tok.ends_with(&format!("/{base}"))
        || tok.ends_with(launcher_name)
}

/// JS `wrapPaneLaunchArgv(engine, tokens)` with an explicit launcher
/// path (final assembly resolves it like `resolvePaneLauncher`).
pub fn wrap_pane_launch_argv(
    engine: &str,
    tokens: &[String],
    launcher_path: Option<&Path>,
) -> Vec<String> {
    let arr: Vec<String> = tokens
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
    if arr.is_empty() {
        return arr;
    }
    let Some(spec) = get_engine_spec(engine) else {
        return arr;
    };
    let Some(launcher_name) = &spec.pane_launcher else {
        return arr;
    };
    let Some(launcher_path) = launcher_path else {
        return arr;
    };
    if is_launcher_token_match(&arr[0], launcher_name, launcher_path) {
        return arr;
    }
    let mut out = vec![launcher_path.to_string_lossy().to_string()];
    out.extend(arr);
    out
}

/// JS `wrapPaneLaunchCommand(engine, cmdStr)` with explicit launcher.
pub fn wrap_pane_launch_command(
    engine: &str,
    cmd: &str,
    launcher_path: Option<&Path>,
) -> String {
    let trimmed = cmd.trim_start();
    if trimmed.is_empty() {
        return cmd.to_string();
    }
    let Some(spec) = get_engine_spec(engine) else {
        return cmd.to_string();
    };
    let Some(launcher_name) = &spec.pane_launcher else {
        return cmd.to_string();
    };
    let Some(launcher_path) = launcher_path else {
        return cmd.to_string();
    };
    let first_tok = codinghub_engines::tokenize_argv(trimmed)
        .into_iter()
        .next()
        .unwrap_or_default();
    if is_launcher_token_match(&first_tok, launcher_name, launcher_path) {
        return cmd.to_string();
    }
    format!("{} {trimmed}", shell_single_quote(&launcher_path.to_string_lossy()))
}

/// JS `paneFullAccessFlagsEnv(engine)` (engines.mjs:1327).
pub fn pane_full_access_flags_env(engine: &str) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let Some(spec) = get_engine_spec(engine) else {
        return out;
    };
    if spec.pane_launcher.is_none() {
        return out;
    }
    out.insert(
        "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
        spec.full_access_flags.join(" "),
    );
    out
}

/// JS `paneEnvPrefix(engine)` (engines.mjs:1336).
pub fn pane_env_prefix(engine: &str) -> String {
    pane_full_access_flags_env(engine)
        .iter()
        .map(|(k, v)| format!("{k}={}", shell_single_quote(v)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Default pane-launcher resolution (JS `resolvePaneLauncher`
/// existence-gated search over deps candidates).
pub fn resolve_pane_launcher_default(engine: &str, deps: &RotateDeps) -> Option<PathBuf> {
    let spec = get_engine_spec(engine)?;
    let launcher = spec.pane_launcher.clone()?;
    if launcher.contains("..") {
        return None;
    }
    if launcher.starts_with('/') {
        let p = PathBuf::from(&launcher);
        return p.exists().then_some(p);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = deps.env.get("CODINGHUB_DEPLOY_SCRIPTS_DIR").filter(|s| !s.trim().is_empty()) {
        candidates.push(PathBuf::from(dir.trim()).join(&launcher));
    }
    if let Some(self_path) = &deps.self_path
        && let Some(parent) = self_path.parent() {
            candidates.push(parent.join(&launcher));
        }
    candidates.push(
        deps.host_home_path()
            .join(".local")
            .join("share")
            .join("codinghub")
            .join("scripts")
            .join(&launcher),
    );
    candidates.push(
        deps.host_home_path()
            .join(".local")
            .share()
            .join("codinghub")
            .join("scripts")
            .join(&launcher),
    );
    candidates.into_iter().find(|p| p.exists())
}

trait ShareJoin {
    fn share(&self) -> PathBuf;
}
impl ShareJoin for PathBuf {
    fn share(&self) -> PathBuf {
        self.join("share")
    }
}

/// JS `launchArgvTokens(engine, fullAccess, opts)` core over the
/// compiled spec (engines.mjs:2802).
pub fn launch_argv_tokens(
    engine: &str,
    full_access: bool,
    disable_native: bool,
) -> Option<Vec<String>> {
    let spec = get_engine_spec(engine)?;
    let toks = if full_access {
        if spec.launch_full_access.is_empty() {
            spec.launch_standard.clone()
        } else {
            spec.launch_full_access.clone()
        }
    } else {
        spec.launch_standard.clone()
    };
    if toks.is_empty() {
        return None;
    }
    Some(if disable_native {
        append_disable_native_subagent_flags(engine, &toks, true)
    } else {
        toks
    })
}

fn quote_join(tokens: &[String]) -> String {
    tokens
        .iter()
        .filter(|t| !t.is_empty())
        .map(|t| shell_single_quote(t))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the config-driven CLI suffix for an optional one-shot `launch_prompt`
/// (zero engine-name branching; reads `[engine.launchPrompt]` from `engines.json`).
pub fn format_launch_prompt_cli_suffix(
    launch_engine: &str,
    launch_prompt: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(prompt) = launch_prompt.filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let lp_spec = get_engine_spec(launch_engine)
        .map(|spec| spec.launch_prompt.clone())
        .unwrap_or_default();
    let toks = codinghub_engines::launch_prompt_cli_tokens(&lp_spec, prompt)?;
    if toks.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        toks.iter()
            .map(|t| shell_single_quote(t))
            .collect::<Vec<_>>()
            .join(" "),
    ))
}

fn fresh_launch_command(
    engine: &str,
    fg_argv: Option<&str>,
    full_access: bool,
    disable_native: bool,
) -> Option<String> {
    let finish = |toks: Vec<String>| -> Option<String> {
        let stripped: Vec<String> = strip_disable_native_subagent_flags(
            "*",
            &codinghub_engines::strip_launch_prompt_args(
                &get_engine_spec(engine).map(|s| s.launch_prompt.clone()).unwrap_or_default(),
                &codinghub_engines::strip_model_effort_args(
                    engine,
                    &strip_session_args(engine, &toks),
                ),
            ),
        )
        .into_iter()
        .filter(|t| !t.is_empty() && !(t.contains('=') && crate::revive::is_claude_subagent_model_env_key(t.split('=').next().unwrap_or(""))))
        .collect();
        let cmd_toks = if disable_native {
            append_disable_native_subagent_flags(engine, &stripped, true)
        } else {
            stripped
        };
        if cmd_toks.is_empty() {
            None
        } else {
            Some(quote_join(&cmd_toks))
        }
    };
    if let Some(toks) = launch_argv_tokens(engine, full_access, disable_native)
        && let Some(cmd) = finish(toks) {
            return Some(cmd);
        }
    if let Some(spec) = get_engine_spec(engine) {
        let tpl = if full_access {
            spec.resume_full_access.clone().or_else(|| spec.resume_standard.clone())
        } else {
            spec.resume_standard.clone()
        };
        if let Some(toks) = tpl
            && let Some(cmd) = finish(toks) {
                return Some(cmd);
            }
    }
    let raw = fg_argv.unwrap_or("").trim();
    if raw.is_empty() {
        return None;
    }
    let lp_spec = get_engine_spec(engine)
        .map(|spec| spec.launch_prompt.clone())
        .unwrap_or_default();
    let raw_toks: Vec<String> = shell_split(raw)
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect();
    let toks = codinghub_engines::strip_launch_prompt_args(&lp_spec, &raw_toks);
    finish(toks)
}

/// JS `rewriteRunSessionScript(engine, scriptPath, newId, extraArgs, opts)`
/// (rotate.mjs:1836). `pane_launcher_path` stands in for the JS
/// `resolvePaneLauncher` lookup (final assembly injects it).
pub fn rewrite_run_session_script(
    engine: &str,
    script_path: &Path,
    new_id: Option<&str>,
    extra_args: &[String],
    disable_native: bool,
    pane_launcher_path: Option<&Path>,
) -> RewriteScriptOutcome {
    rewrite_run_session_script_with_launch_prompt(
        engine,
        script_path,
        new_id,
        extra_args,
        disable_native,
        pane_launcher_path,
        None,
    )
}

/// Same as [`rewrite_run_session_script`] with an optional one-shot `launch_prompt`
/// (ONLY for ephemeral `.run-session.rotate-staging.sh`; never for permanent `run-session.sh`).
pub fn rewrite_run_session_script_with_launch_prompt(
    engine: &str,
    script_path: &Path,
    new_id: Option<&str>,
    extra_args: &[String],
    disable_native: bool,
    pane_launcher_path: Option<&Path>,
    launch_prompt: Option<&str>,
) -> RewriteScriptOutcome {
    let text = match std::fs::read_to_string(script_path) {
        Ok(t) => t,
        Err(e) => {
            return RewriteScriptOutcome {
                ok: false,
                reason: Some(e.to_string()),
            };
        }
    };
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let exec_re = regex::Regex::new(r"^exec\s+");
    let Ok(exec_re) = exec_re else {
        return RewriteScriptOutcome {
            ok: false,
            reason: Some("run-session.sh 无 exec 行".to_string()),
        };
    };
    let Some(idx) = lines.iter().rposition(|l| exec_re.is_match(l)) else {
        return RewriteScriptOutcome {
            ok: false,
            reason: Some("run-session.sh 无 exec 行".to_string()),
        };
    };
    let exec_body = &lines[idx][5..];
    let toks: Vec<String> = strip_disable_native_subagent_flags(
        "*",
        &codinghub_engines::strip_model_effort_args(
            engine,
            &strip_session_args(
                engine,
                &shell_split(exec_body)
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>(),
            ),
        ),
    )
    .into_iter()
    .filter(|t| !t.is_empty())
    .collect();
    let mut final_toks = toks;
    if let Some(id) = new_id.filter(|s| !s.is_empty()) {
        final_toks.extend(session_args_for(engine, id));
    }
    if !extra_args.is_empty() {
        final_toks.extend(extra_args.iter().cloned());
    }
    let with_disable = if disable_native {
        append_disable_native_subagent_flags(engine, &final_toks, true)
    } else {
        final_toks
    };
    let prompt_suffix = match format_launch_prompt_cli_suffix(engine, launch_prompt) {
        Ok(suf) => suf,
        Err(reason) => {
            return RewriteScriptOutcome {
                ok: false,
                reason: Some(reason),
            };
        }
    };
    let wrapped = wrap_pane_launch_argv(engine, &with_disable, pane_launcher_path);
    if wrapped.is_empty() {
        return RewriteScriptOutcome {
            ok: false,
            reason: Some("exec 行剥参会话参数后为空".to_string()),
        };
    }
    let exec_line = match &prompt_suffix {
        Some(suf) => format!("exec {} {suf}", quote_join(&wrapped)),
        None => format!("exec {}", quote_join(&wrapped)),
    };
    let pane_env = pane_full_access_flags_env(engine);
    let pane_keys: Vec<String> = pane_env.keys().cloned().collect();
    let mut filtered: Vec<String> = Vec::new();
    let mut exec_idx: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if i == idx {
            exec_idx = Some(filtered.len());
            filtered.push(exec_line.clone());
            continue;
        }
        if pane_keys.iter().any(|k| line.starts_with(&format!("export {k}="))) {
            continue;
        }
        filtered.push(line.clone());
    }
    if !pane_keys.is_empty()
        && let Some(at) = exec_idx {
            let export_lines: Vec<String> = pane_keys
                .iter()
                .map(|k| format!("export {k}={}", shell_single_quote(&pane_env[k])))
                .collect();
            for (off, line) in export_lines.iter().enumerate() {
                filtered.insert(at + off, line.clone());
            }
        }
    match lock::atomic_write_text(script_path, &filtered.join("\n")) {
        Ok(()) => RewriteScriptOutcome {
            ok: true,
            reason: None,
        },
        Err(e) => RewriteScriptOutcome {
            ok: false,
            reason: Some(e.message.clone()),
        },
    }
}

/// JS `syncRunSessionDisableFlags(engine, scriptPath, disableNative)`
/// (rotate.mjs:1879) — delegated to the revive port, whose
/// implementation is this exact function (strip `*`, re-append when
/// enabled, atomic rewrite only on change).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncDisableFlagsOutcome {
    /// Whether the sync succeeded.
    pub ok: bool,
    /// Whether the script changed.
    pub changed: bool,
    /// Failure reason.
    pub reason: Option<String>,
}

/// [`sync_run_session_disable_flags`] (rotate.mjs:1879).
pub fn sync_run_session_disable_flags(
    engine: &str,
    script_path: &Path,
    disable_native: bool,
) -> SyncDisableFlagsOutcome {
    let res = crate::revive::sync_run_session_disable_flags(Some(engine), script_path, disable_native);
    SyncDisableFlagsOutcome {
        ok: res.ok,
        changed: res.changed,
        reason: res.reason,
    }
}

// ---------------------------------------------------------------------------
// Relaunch command construction (rotate.mjs:1906-2063)
// ---------------------------------------------------------------------------

/// Build-relaunch parameters (JS `buildRelaunchCommand` opts).
#[derive(Debug, Clone, Default)]
pub struct BuildRelaunchParams {
    /// Original engine.
    pub engine: String,
    /// Launch engine (default: engine).
    pub launch_engine: Option<String>,
    /// Cross-engine flag.
    pub cross_engine: bool,
    /// Explicit agent choice flag.
    pub explicit_agent_choice: bool,
    /// Isolated instance script, when resolved.
    pub iso1: Option<InstanceScript>,
    /// Pre-stop foreground argv line.
    pub fg_argv: String,
    /// Post-stop labels.
    pub labels: BTreeMap<String, String>,
    /// Full-access tier flag.
    pub full_access: bool,
    /// Disable-native-subagents flag.
    pub disable_native: bool,
    /// Extra model/effort args.
    pub extra_args: Vec<String>,
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Explicit shims dir.
    pub shims_dir: Option<String>,
    /// agy default home override (outer None = read pointer).
    pub agy_default_home: Option<Option<PathBuf>>,
    /// Mail inject plan.
    pub mail_inject: Option<MailInjectPlan>,
    /// Resolved profile.
    pub profile_resolved: Option<ResolvedProfile>,
    /// Pane launcher path (final assembly resolution).
    pub pane_launcher_path: Option<PathBuf>,
    /// Environment map.
    pub env: HashMap<String, String>,
    /// Self script path (shims resolution).
    pub self_path: Option<PathBuf>,
    /// Optional one-shot launch prompt (D-153; omitted/empty keeps command byte-for-byte identical).
    pub launch_prompt: Option<String>,
}

/// Build-relaunch outcome (JS `{ok, cmd, reason}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildRelaunchOutcome {
    /// Whether a command was built.
    pub ok: bool,
    /// Built command.
    pub cmd: Option<String>,
    /// Failure reason.
    pub reason: Option<String>,
}

fn apply_host_params(params: &BuildRelaunchParams, host_home: Option<&Path>) -> ApplyHostAccountParams {
    ApplyHostAccountParams {
        host_home: host_home.map(Path::to_path_buf),
        shims_dir: params.shims_dir.clone(),
        agy_default_home: params.agy_default_home.clone(),
        env: params.env.clone(),
        self_path: params.self_path.clone(),
    }
}

fn apply_mail_inject_with_env_rules(cmd: &str, launch_engine: &str, plan: &MailInjectPlan) -> String {
    if launch_engine == "agy" {
        crate::revive::apply_mail_inject_to_command(cmd, plan)
    } else {
        let mut without_env = plan.clone();
        let mail_env = without_env.env.clone();
        without_env.env = BTreeMap::new();
        let applied = crate::revive::apply_mail_inject_to_command(cmd, &without_env);
        if mail_env.is_empty() {
            applied
        } else {
            insert_env_assignments_after_unsets(&applied, &mail_env)
        }
    }
}

/// JS `buildRelaunchCommand({...})` (rotate.mjs:1906): pure command
/// construction (zero file I/O).
#[allow(clippy::too_many_lines)]
pub fn build_relaunch_command(params: &BuildRelaunchParams) -> BuildRelaunchOutcome {
    let engine = params.engine.as_str();
    let launch_engine_owned = params
        .launch_engine
        .clone()
        .unwrap_or_else(|| engine.to_string());
    let launch_engine = launch_engine_owned.as_str();
    let profile = params.profile_resolved.as_ref();
    let profile_kind = match profile {
        Some(p) if p.ok => p.kind.as_str(),
        _ => "",
    };
    let has_profile = matches!(
        profile_kind,
        "native" | "account_home" | "api_replica" | "instance"
    );
    let profile_home: Option<String> = if has_profile {
        let p = profile.expect("has_profile implies profile");
        let home = p.account_home.clone().unwrap_or_else(|| {
            if profile_kind == "native" {
                params
                    .host_home
                    .clone()
                    .unwrap_or_else(host_homedir)
                    .to_string_lossy()
                    .to_string()
            } else {
                String::new()
            }
        });
        Some(home)
    } else {
        None
    };
    let host_home_opt = params.host_home.clone();
    let env_params = |host_home: Option<&Path>| apply_host_params(params, host_home);

    let mut cmd: String;
    if let Some(iso1) = &params.iso1 {
        if !has_profile {
            let pane_env = pane_env_prefix(engine);
            let base_iso_cmd = format!("bash {}", shell_single_quote(&iso1.script_path.to_string_lossy()));
            if launch_engine == "agy" && engine == "agy" {
                cmd = if pane_env.is_empty() {
                    base_iso_cmd
                } else {
                    format!("{pane_env} {base_iso_cmd}")
                };
            } else {
                let mut assignments: Vec<String> = Vec::new();
                if !pane_env.is_empty() {
                    assignments.push(pane_env);
                }
                if launch_engine == "claude" {
                    assignments.push(CLAUDE_SUGGESTION_ENV_ASSIGN.to_string());
                }
                cmd = format!("{} {base_iso_cmd}", non_agy_env_prefix(&[], &assignments));
            }
        } else {
            // hasProfile with iso1: JS falls into the host-default
            // branch below (iso1 only wins when !hasProfile).
            return build_relaunch_host_branch(params, engine, launch_engine, profile_kind, profile_home.as_deref());
        }
    } else {
        return build_relaunch_host_branch_and_finish(
            params,
            engine,
            launch_engine,
            profile_kind,
            profile_home.as_deref(),
            &env_params(Some(host_home_opt.as_deref().unwrap_or(Path::new(""))).filter(|p| !p.as_os_str().is_empty())),
        );
    }
    if let Some(plan) = &params.mail_inject {
        cmd = apply_mail_inject_with_env_rules(&cmd, launch_engine, plan);
    }
    cmd = crate::revive::apply_claude_subagent_model_env_cleanup(&cmd, &crate::revive::claude_subagent_model_env_keys(&params.env));
    BuildRelaunchOutcome {
        ok: true,
        cmd: Some(cmd),
        reason: None,
    }
}

fn build_relaunch_host_branch(
    params: &BuildRelaunchParams,
    engine: &str,
    launch_engine: &str,
    profile_kind: &str,
    profile_home: Option<&str>,
) -> BuildRelaunchOutcome {
    let _ = (engine, launch_engine, profile_kind, profile_home);
    build_relaunch_host_branch_and_finish(
        params,
        engine,
        launch_engine,
        profile_kind,
        profile_home,
        &apply_host_params(params, params.host_home.as_deref()),
    )
}

#[allow(clippy::too_many_lines)]
fn build_relaunch_host_branch_and_finish(
    params: &BuildRelaunchParams,
    engine: &str,
    launch_engine: &str,
    profile_kind: &str,
    profile_home: Option<&str>,
    _env_params: &ApplyHostAccountParams,
) -> BuildRelaunchOutcome {
    let has_profile = matches!(
        profile_kind,
        "native" | "account_home" | "api_replica" | "instance"
    );
    let base_cmd_owned = if params.cross_engine {
        fresh_launch_command(launch_engine, None, params.full_access, params.disable_native)
    } else {
        fresh_launch_command(engine, Some(&params.fg_argv), params.full_access, params.disable_native)
    };
    let Some(base_cmd) = base_cmd_owned else {
        return BuildRelaunchOutcome {
            ok: false,
            cmd: None,
            reason: Some("无可用全新启动命令".to_string()),
        };
    };
    let with_args = if params.extra_args.is_empty() {
        base_cmd
    } else {
        format!("{base_cmd} {}", quote_join(&params.extra_args))
    };
    let wrapped_cmd = wrap_pane_launch_command(launch_engine, &with_args, params.pane_launcher_path.as_deref());
    let pane_env = pane_env_prefix(launch_engine);
    let pane_wrapped_cmd = if pane_env.is_empty() {
        wrapped_cmd
    } else {
        format!("{pane_env} {wrapped_cmd}")
    };
    let host_home_for_apply = params.host_home.clone();
    let mut cmd: String;
    if has_profile {
        if launch_engine == "agy" {
            let host = host_home_for_apply.clone().unwrap_or_else(host_homedir);
            cmd = rebuild_agy_launch_command(
                &pane_wrapped_cmd,
                profile_home,
                Some(&host),
            );
        } else {
            let profile = params.profile_resolved.as_ref().expect("profile");
            let offline = build_offline_profile_env_spec(launch_engine, profile_kind, profile_home);
            let raw_env: BTreeMap<String, String> = if profile.env.is_empty() {
                offline.env.clone()
            } else {
                profile.env.clone()
            };
            let raw_unset: Vec<String> = if profile.unset_env.is_empty() {
                offline.unset_env.clone()
            } else {
                profile.unset_env.clone()
            };
            let mut unset_set: Vec<String> = Vec::new();
            let mut unset_seen: HashSet<String> = HashSet::new();
            let add_unset = |u: &str, seen: &mut HashSet<String>, list: &mut Vec<String>| {
                let k = u.trim().to_string();
                if !k.is_empty()
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !k.starts_with(|c: char| c.is_ascii_digit())
                    && seen.insert(k.clone())
                {
                    list.push(k);
                }
            };
            if params.cross_engine {
                for u in [
                    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
                    "AGY_SHIM_BYPASS",
                    "AGY_CLI_DISABLE_AUTO_UPDATE",
                ] {
                    add_unset(u, &mut unset_seen, &mut unset_set);
                }
            }
            if profile_kind == "native" {
                for v in ALL_NON_AGY_CONFIG_DIR_VARS {
                    add_unset(v, &mut unset_seen, &mut unset_set);
                }
            }
            for v in NON_AGY_SANITIZE_ENV_VARS {
                add_unset(v, &mut unset_seen, &mut unset_set);
            }
            for u in &raw_unset {
                add_unset(u, &mut unset_seen, &mut unset_set);
            }
            let mut env_entries: Vec<(String, String)> = Vec::new();
            let mut env_seen: HashSet<String> = HashSet::new();
            for (k, v) in &raw_env {
                let key = k.trim().to_string();
                if key.is_empty()
                    || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    || key.starts_with(|c: char| c.is_ascii_digit())
                {
                    continue;
                }
                if key == "HOME" {
                    continue;
                }
                unset_set.retain(|u| u != &key);
                unset_seen.remove(&key);
                if env_seen.insert(key.clone()) {
                    env_entries.push((key, v.clone()));
                }
            }
            if profile_kind == "native"
                && let Some(bypass) =
                    engine_shim_bypass_var(&normalize_engine_for_profile_match(launch_engine))
                    && !env_seen.contains(bypass) {
                        env_entries.push((bypass.to_string(), "1".to_string()));
                        env_seen.insert(bypass.to_string());
                    }
            if params.cross_engine {
                let home_val = host_home_for_apply
                    .clone()
                    .unwrap_or_else(host_homedir)
                    .to_string_lossy()
                    .to_string();
                // JS Map.set: replaces in place if present, else appends.
                upsert_env_entry(&mut env_entries, "HOME", home_val);
                upsert_env_entry(
                    &mut env_entries,
                    "DBUS_SESSION_BUS_ADDRESS",
                    "unix:path=$XDG_RUNTIME_DIR/bus".to_string(),
                );
            }
            if launch_engine == "claude" && !env_seen.contains("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION") {
                env_entries.push((
                    "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION".to_string(),
                    "false".to_string(),
                ));
            }
            let mut env_parts: Vec<String> = Vec::new();
            for u in &unset_set {
                env_parts.push(format!("-u {u}"));
            }
            for (k, v) in &env_entries {
                if k == "DBUS_SESSION_BUS_ADDRESS" && v == "unix:path=$XDG_RUNTIME_DIR/bus" {
                    env_parts.push(format!("{k}={v}"));
                } else {
                    env_parts.push(format!("{k}={}", shell_single_quote(v)));
                }
            }
            let suffix = if launch_engine == "claude" {
                format!(" {CLAUDE_SUGGESTION_SETTINGS_ARGS}")
            } else {
                String::new()
            };
            cmd = if env_parts.is_empty() {
                format!("{pane_wrapped_cmd}{suffix}")
            } else {
                format!("env {} {pane_wrapped_cmd}{suffix}", env_parts.join(" "))
            };
            let host = host_home_for_apply.clone().unwrap_or_else(host_homedir);
            cmd = apply_host_account_environment(
                &cmd,
                launch_engine,
                &apply_host_params(params, Some(&host)),
            );
        }
    } else if params.cross_engine && launch_engine != "agy" {
        let suffix = if launch_engine == "claude" {
            format!(" {CLAUDE_SUGGESTION_SETTINGS_ARGS}")
        } else {
            String::new()
        };
        cmd = format!(
            "{} {pane_wrapped_cmd}{suffix}",
            cross_engine_launch_prefix(launch_engine, params.host_home.as_deref())
        );
        cmd = apply_host_account_environment(
            &cmd,
            launch_engine,
            &apply_host_params(params, params.host_home.as_deref()),
        );
    } else if !params.cross_engine && engine == "agy" && !params.explicit_agent_choice {
        let agy_label = params.labels.get("codinghub.agy_home").cloned();
        cmd = match &agy_label {
            Some(label) if !label.is_empty() => {
                rebuild_agy_launch_command(&pane_wrapped_cmd, Some(label), params.host_home.as_deref())
            }
            _ => apply_host_account_environment(
                &pane_wrapped_cmd,
                "agy",
                &apply_host_params(params, params.host_home.as_deref()),
            ),
        };
    } else if launch_engine == "agy" {
        cmd = apply_host_account_environment(
            &pane_wrapped_cmd,
            "agy",
            &apply_host_params(params, params.host_home.as_deref()),
        );
    } else if launch_engine == "claude" {
        cmd = format!(
            "{} {}",
            non_agy_env_prefix(&[], &[]),
            wrap_claude_no_suggestion_command(&pane_wrapped_cmd)
        );
        cmd = apply_host_account_environment(
            &cmd,
            launch_engine,
            &apply_host_params(params, params.host_home.as_deref()),
        );
    } else {
        cmd = format!("{} {pane_wrapped_cmd}", non_agy_env_prefix(&[], &[]));
        cmd = apply_host_account_environment(
            &cmd,
            launch_engine,
            &apply_host_params(params, params.host_home.as_deref()),
        );
    }
    if let Some(plan) = &params.mail_inject {
        cmd = apply_mail_inject_with_env_rules(&cmd, launch_engine, plan);
    }
    cmd = crate::revive::apply_claude_subagent_model_env_cleanup(&cmd, &crate::revive::claude_subagent_model_env_keys(&params.env));
    match format_launch_prompt_cli_suffix(launch_engine, params.launch_prompt.as_deref()) {
        Ok(Some(suf)) => {
            cmd = format!("{cmd} {suf}");
        }
        Ok(None) => {}
        Err(reason) => {
            return BuildRelaunchOutcome {
                ok: false,
                cmd: None,
                reason: Some(reason),
            };
        }
    }
    BuildRelaunchOutcome {
        ok: true,
        cmd: Some(cmd),
        reason: None,
    }
}

fn upsert_env_entry(entries: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(existing) = entries.iter_mut().find(|(k, _)| k == key) {
        existing.1 = value;
    } else {
        entries.push((key.to_string(), value));
    }
}

// ---------------------------------------------------------------------------
// Roster native-id writeback (rotate.mjs:2066-2122)
// ---------------------------------------------------------------------------

fn roster_patch_native(native_id: Option<&str>) -> codinghub_project::roster::RosterMemberPatch {
    codinghub_project::roster::RosterMemberPatch {
        native_id: native_id.map(str::to_string),
        ..Default::default()
    }
}

/// JS `updateRosterNativeId(root, role, newNativeId, onLog)`
/// (rotate.mjs:2066).
pub fn update_roster_native_id(
    root: &Path,
    role: &str,
    new_native_id: &str,
    on_log: &LogFn,
) -> bool {
    let patch = roster_patch_native(Some(new_native_id));
    let log = on_log.clone();
    let result = codinghub_project::roster::update_roster_member(
        root,
        role,
        &patch,
        move |name: &str, detail: &str| log(name, detail),
    );
    match result {
        Ok(res) if res.ok => {
            let short: String = new_native_id.chars().take(12).collect();
            on_log(
                &format!("{role} roster 第 4 列回写"),
                &format!("原生会话id → {short}…"),
            );
            true
        }
        Ok(res) => {
            let error = res.error.clone().unwrap_or_default();
            if !res.matched && error.contains("未找到非注释") {
                on_log(
                    &format!("{role} roster 第 4 列回写未命中"),
                    "未找到非注释目标行",
                );
            } else {
                on_log(
                    &format!("{role} roster 第 4 列回写失败"),
                    if error.is_empty() { "回写失败" } else { &error },
                );
            }
            false
        }
        Err(e) => {
            on_log(&format!("{role} roster 第 4 列回写失败"), &e.to_string());
            false
        }
    }
}

/// JS `updateRosterEngineAndNativeId(root, role, targetEngine, newNativeId, onLog)`
/// (rotate.mjs:2088).
pub fn update_roster_engine_and_native_id(
    root: &Path,
    role: &str,
    target_engine: &str,
    new_native_id: &str,
    on_log: &LogFn,
) -> bool {
    let patch = codinghub_project::roster::RosterMemberPatch {
        engine: Some(target_engine.to_string()),
        native_id: Some(new_native_id.to_string()),
        ..Default::default()
    };
    let log = on_log.clone();
    let result = codinghub_project::roster::update_roster_member(
        root,
        role,
        &patch,
        move |name: &str, detail: &str| log(name, detail),
    );
    match result {
        Ok(res) if res.ok => {
            let short: String = new_native_id.chars().take(12).collect();
            on_log(
                &format!("{role} roster 第 2/4 列回写"),
                &format!("引擎 → {target_engine}、原生会话id → {short}…"),
            );
            true
        }
        Ok(res) => {
            let error = res.error.clone().unwrap_or_default();
            if !res.matched && error.contains("未找到非注释") {
                on_log(
                    &format!("{role} roster 第 2/4 列回写未命中"),
                    "未找到非注释目标行",
                );
            } else {
                on_log(
                    &format!("{role} roster 第 2/4 列回写失败"),
                    if error.is_empty() { "回写失败" } else { &error },
                );
            }
            false
        }
        Err(e) => {
            on_log(&format!("{role} roster 第 2/4 列回写失败"), &e.to_string());
            false
        }
    }
}


/// C1448 §4.1: real old-session rollback — resurrect the original
/// session through `revive::heal_member` over the mandatory
/// `TerminalIo` gateway. Used when no injected rollback closure is
/// configured (the `RotateDeps::new` default closure routes here
/// too), so a failed relaunch into an idle shell always attempts a
/// genuine revive instead of failing closed as "not configured".
pub fn rollback_via_heal_member(
    req: &RollbackReq,
    terminal_io: &Arc<dyn crate::traits::TerminalIo>,
    env: &HashMap<String, String>,
) -> RollbackOutcome {
    let fail = |reason: String| RollbackOutcome {
        ok: false,
        reason: Some(reason),
    };
    let roster = match codinghub_project::roster::parse_roster(&req.root) {
        Ok(r) => r,
        Err(e) => return fail(format!("rollback roster parse failed: {e}")),
    };
    let Some(member) = roster
        .members
        .iter()
        .find(|m| m.role == req.role || m.name == req.role)
        .cloned()
    else {
        return fail(format!("rollback roster member not found: {}", req.role));
    };
    let mut member = member;
    if !req.old_engine.trim().is_empty() {
        member.engine = Some(req.old_engine.clone());
    }
    member.native_id = req.old_native_id.clone();
    member.hc_term = Some(req.term.clone());
    let snap = terminal_io.get_terminal(&req.term).ok().flatten();
    let g = crate::watchdog::observation_from_snapshot(snap.as_ref());
    let obs = crate::revive::ReviveMemberObs {
        member,
        g,
        core_seat_state: None,
        resume_runtime: None,
    };
    let mut ctx = crate::revive::HealContext::new(terminal_io.clone(), roster.full_access);
    ctx.root = req.root.clone();
    ctx.env = Some(env.clone());
    ctx.ignore_hold = true;
    ctx.allow_rotating_retry = true;
    match crate::revive::heal_member(&obs, &ctx) {
        Ok(out) if out.ok => RollbackOutcome {
            ok: true,
            reason: None,
        },
        Ok(out) => fail(format!("{}: {}", out.reason, out.detail)),
        Err(e) => fail(e.message),
    }
}

/// JS `patchLatestNewSessionId(handoffDir, newId)` (internal,
/// rotate.mjs:2108): rewrite the first YAML block's
/// `new_session_id`, redacting before write (C1274). Redaction
/// failure skips the write entirely.
pub fn patch_latest_new_session_id(handoff_dir: &Path, new_id: &str, deps: &RotateDeps) -> bool {
    let file = handoff_dir.join("LATEST.md");
    let Ok(text) = std::fs::read_to_string(&file) else {
        return false;
    };
    let head_end = text[4.min(text.len())..]
        .find("\n---")
        .map(|i| 4 + i)
        .unwrap_or(text.len());
    let head = &text[..head_end];
    let escaped = new_id.replace('\'', "''");
    let new_head = {
        let re = regex::Regex::new(r"(?m)^new_session_id:.*$");
        match re {
            Ok(re) => re
                .replace(head, format!("new_session_id: '{escaped}'"))
                .to_string(),
            Err(_) => head.to_string(),
        }
    };
    if new_head == head {
        // Already patched with this id (idempotent retry) counts
        // as success; a missing field does not.
        let expected = format!("new_session_id: '{escaped}'");
        return head.contains(&expected);
    }
    let joined = format!("{}{}", new_head, &text[head_end..]);
    let redacted = match deps.redact_with(&joined) {
        Ok(r) => r,
        Err(_) => return false,
    };
    lock::atomic_write_text(&file, &redacted).is_ok()
}

// ---------------------------------------------------------------------------
// Foreground predicates (rotate.mjs:2126-2148)
// ---------------------------------------------------------------------------

fn is_shell_fg(fg_argv: &str) -> bool {
    if fg_argv.is_empty() {
        return true;
    }
    regex::Regex::new(r"(^|[\s/])(sh|bash|zsh|fish|dash)\b")
        .map(|re| re.is_match(fg_argv))
        .unwrap_or(false)
}

/// JS `isTargetEngineRunning(g, spec)` (rotate.mjs:2132).
pub fn is_target_engine_running(g: &RotateTermObs, spec: Option<&RotateEngineSpec>) -> bool {
    if g.error {
        return false;
    }
    let Some(spec) = spec else {
        return false;
    };
    if let Some(pattern) = &spec.match_argv
        && regex::Regex::new(pattern)
            .map(|re| re.is_match(&g.fg_argv))
            .unwrap_or(false)
        {
            return true;
        }
    if spec.kind.as_deref() == Some("herdrNative") {
        // C1448 §4.3: `status.app` (via the lifted `status_app`
        // field / snapshot) identifies the newly started engine.
        let app = g.status_app().unwrap_or_default().to_lowercase();
        if app.is_empty() {
            return false;
        }
        if app == spec.hc_agent.clone().unwrap_or_default().to_lowercase() {
            return true;
        }
        return spec
            .hc_agent_aliases
            .iter()
            .any(|a| a.to_lowercase() == app);
    }
    false
}

/// JS `isConfirmedIdleShell(g)` (rotate.mjs:2146).
pub fn is_confirmed_idle_shell(g: &RotateTermObs) -> bool {
    if g.error {
        return false;
    }
    if g.status.is_some() {
        return false;
    }
    let fg_is_main = matches!((g.fg_pid, g.pid), (Some(f), Some(p)) if f == p);
    fg_is_main || is_shell_fg(&g.fg_argv)
}

// ---------------------------------------------------------------------------
// PTY reset (rotate.mjs:2154-2293)
// ---------------------------------------------------------------------------

/// JS `wrapShellResetCommand(cmd)` (rotate.mjs:2168).
pub fn wrap_shell_reset_command(cmd: &str) -> String {
    format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; printf '\\033[2J\\033[H' ; {cmd}")
}

/// JS `resetShellPty(shellPid, deps)` (rotate.mjs:2196): direct PTY
/// reset-sequence write (injected writer / test target file /
/// `/proc/<pid>/fd/1` PTY-gated default) plus SIGINT, fail-silent.
pub fn reset_shell_pty(shell_pid: i64, deps: Option<&RotateDeps>) {
    // No full RotateDeps is fabricated for the `None` path (the two
    // external gateways are required); the env snapshot and the
    // injected seams are lifted into locals instead.
    let (env_map, injected_write_pty, injected_signal, settle_fn, poll_ms_val, sleep_fn) =
        match deps {
            Some(d) => (
                d.env.clone(),
                d.write_pty.clone(),
                d.signal_pid.clone(),
                d.pty_settle_ms.clone(),
                d.poll_ms(),
                d.sleep_fn.clone(),
            ),
            None => (
                crate::test_guard::process_env(),
                None,
                None,
                None,
                400,
                None,
            ),
        };
    let pid = shell_pid;
    if pid <= 1 || pid == std::process::id() as i64 {
        return;
    }
    let inject_target = env_map
        .get("ROTATE_PTY_RESET_TARGET")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let test_harness = env_map.contains_key("HC_BIN");
    let disable_write = env_map.get("ROTATE_DISABLE_PTY_WRITE").map(|s| s.as_str()) == Some("1");
    let mut acted = false;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(write_pty) = &injected_write_pty {
            if !disable_write {
                write_pty(pid, SHELL_PTY_RESET_SEQ);
                acted = true;
            }
        } else if !inject_target.is_empty() {
            if !disable_write
                && std::fs::write(&inject_target, SHELL_PTY_RESET_SEQ).is_ok() {
                    acted = true;
                }
        } else if !test_harness && !disable_write {
            let fd1 = Path::new("/proc").join(pid.to_string()).join("fd").join("1");
            let Ok(target) = std::fs::read_link(&fd1) else {
                return;
            };
            let target_s = target.to_string_lossy();
            let is_pty = regex::Regex::new(r"^/dev/(pts/\d+|tty|console)")
                .map(|re| re.is_match(&target_s))
                .unwrap_or(false);
            if !is_pty {
                return;
            }
            if std::fs::write(&fd1, SHELL_PTY_RESET_SEQ).is_ok() {
                acted = true;
            }
        }
        if let Some(signal_fn) = &injected_signal {
            signal_fn(pid, "SIGINT");
            acted = true;
        } else if !test_harness {
            let _ = default_signal_pid(pid, "SIGINT");
            acted = true;
        }
        if acted {
            let settle = match &settle_fn {
                Some(f) => f(),
                None => match env_map.get("ROTATE_PTY_SETTLE_MS") {
                    Some(raw) => raw
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .map(|v| v.max(0.0) as i64)
                        .unwrap_or(0),
                    None => {
                        if poll_ms_val <= 50 {
                            0
                        } else {
                            120
                        }
                    }
                },
            };
            match &sleep_fn {
                Some(f) => f(settle),
                None => default_sleep(settle),
            }
        }
    }));
    let _ = result;
}

// ---------------------------------------------------------------------------
// Descendants + native-direct detection (rotate.mjs:2305-2372)
// ---------------------------------------------------------------------------

/// JS `listDescendantPids(rootPid, procRoot)` (rotate.mjs:2305):
/// post-order descendants (children first), excluding the root.
pub fn list_descendant_pids(root_pid: i64, proc_root: &Path) -> Vec<i64> {
    if root_pid <= 0 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut children_by_ppid: HashMap<i64, Vec<i64>> = HashMap::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.chars().all(|c| c.is_ascii_digit()) || name.is_empty() {
            continue;
        }
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(proc_root.join(&name).join("stat")) else {
            continue;
        };
        let Some(rp) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[rp + 2..].split_whitespace().collect();
        // fields[1] is ppid (field 4 overall, after comm).
        let Some(ppid_raw) = fields.get(1) else {
            continue;
        };
        if let Ok(ppid) = ppid_raw.parse::<i64>()
            && ppid > 0 {
                children_by_ppid.entry(ppid).or_default().push(pid);
            }
    }
    let mut visited: HashSet<i64> = HashSet::new();
    visited.insert(root_pid);
    let mut order: Vec<i64> = Vec::new();
    fn walk(
        p: i64,
        map: &HashMap<i64, Vec<i64>>,
        visited: &mut HashSet<i64>,
        order: &mut Vec<i64>,
    ) {
        if let Some(kids) = map.get(&p) {
            for k in kids {
                if !visited.insert(*k) {
                    continue;
                }
                walk(*k, map, visited, order);
                order.push(*k);
            }
        }
    }
    walk(root_pid, &children_by_ppid, &mut visited, &mut order);
    order
}

/// JS `detectNativeDirectPane(g)` (rotate.mjs:2348).
pub fn detect_native_direct_pane(g: &RotateTermObs) -> bool {
    if g.error {
        return false;
    }
    let (Some(pid), Some(fg_pid)) = (g.pid, g.fg_pid) else {
        return false;
    };
    if fg_pid != pid {
        return false;
    }
    let argv = g.argv_text().trim();
    if argv.is_empty() || is_shell_fg(argv) {
        return false;
    }
    if g.status.is_some() {
        return true;
    }
    if regex::Regex::new(r"(?i)\b(claude|codex|gemini|pi|kimi|zcode|agy|opencode|omp|node|python3?)\b")
        .map(|re| re.is_match(argv))
        .unwrap_or(false)
    {
        return true;
    }
    for spec in load_rotate_engine_specs().values() {
        if let Some(pattern) = &spec.match_argv
            && regex::Regex::new(pattern)
                .map(|re| re.is_match(argv))
                .unwrap_or(false)
            {
                return true;
            }
    }
    false
}

fn fabricated_obs(pid: Option<i64>, fg_pid: Option<i64>, fg_argv: &str) -> RotateTermObs {
    RotateTermObs {
        pid,
        fg_pid,
        fg_argv: fg_argv.to_string(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Stop-old (rotate.mjs:2373-2505)
// ---------------------------------------------------------------------------

/// Mark the process-wide active surgery as the keep enabler
/// (C1490 §II.3): called by the native-direct stop-old path right
/// after it successfully turns pane keep on.
fn note_active_keep_enabled() {
    if let Ok(guard) = ACTIVE_SURGERY_STATE.lock()
        && let Some(state) = guard.as_ref()
    {
        state
            .keep_enabled_by_surgery
            .store(true, Ordering::SeqCst);
    }
}

/// JS `stopNativeDirectViaKeep(deps, term, mainPid, onLog)`
/// (rotate.mjs:2373).
pub fn stop_native_direct_via_keep(
    deps: &RotateDeps,
    term: &str,
    main_pid: i64,
    on_log: &LogFn,
) -> StopOutcome {
    let proc_root = deps.proc_root_path();
    // C1475 §4.4: keep on/off goes through the mandatory
    // `TerminalIo::set_keep` gateway (`hc keep` / `hc keep --off`
    // in the final assembly). The legacy `hc` runner remains only
    // as a fallback for assemblies that have not implemented
    // `set_keep` yet — a `set_keep` success is authoritative.
    let mut keep_detail = String::new();
    let keep_ok = match deps.terminal_io.set_keep(term, true) {
        Ok(()) => true,
        Err(e) => {
            keep_detail = e.message.clone();
            deps.hc_call(&["keep".to_string(), term.to_string()], 15_000)
                .status
                == 0
        }
    };
    if !keep_ok {
        let detail: String = keep_detail.chars().take(120).collect();
        return StopOutcome {
            ok: false,
            pre_stop_fail: Some(true),
            reason: Some(format!(
                "native_direct_pane: hc keep 开启失败（{detail}），无法停旧回 shell"
            )),
            code: Some("native_direct_pane".to_string()),
            ..Default::default()
        };
    }
    // C1490 §II.3: record that this surgery enabled keep, so the
    // abort/failure finalization may release it — and only then.
    if let Some(controller) = &deps.worker_signal {
        controller.note_keep_enabled_by_surgery();
    }
    note_active_keep_enabled();
    let keep_held = Arc::new(Mutex::new(true));
    let make_release = |deps: &RotateDeps, term: &str, held: Arc<Mutex<bool>>| -> ReleaseKeepFn {
        let term_owned = term.to_string();
        let hc = deps.hc.clone();
        let io = deps.terminal_io.clone();
        Arc::new(move || {
            let mut guard = held.lock().unwrap_or_else(|e| e.into_inner());
            if !*guard {
                return;
            }
            *guard = false;
            drop(guard);
            if io.set_keep(&term_owned, false).is_err()
                && let Some(f) = &hc
            {
                let _ = f(
                    &["keep".to_string(), term_owned.clone(), "--off".to_string()],
                    5_000,
                );
            }
        })
    };
    let release_keep = make_release(deps, term, keep_held.clone());
    let _ = deps.signal(main_pid, "SIGKILL");
    on_log(
        "keep 停旧已发 SIGKILL 主进程",
        &format!("term={term} mainPid={main_pid}"),
    );
    let deadline = deps.now_ms() + deps.stop_timeout_ms();
    let mut round: i64 = 0;
    let mut interrupted = false;
    loop {
        round += 1;
        let g = deps.hc_get_obs(term);
        if !g.error {
            let new_pid = g.pid;
            let fg_str = g.argv_text().to_string();
            let shell_back = matches!(new_pid, Some(p) if p != main_pid)
                && (is_shell_fg(&fg_str)
                    || (matches!((g.fg_pid, new_pid), (Some(f), Some(n)) if f == n)
                        && is_shell_fg(&fg_str)));
            if shell_back {
                on_log(
                    "keep 停旧已补出 shell",
                    &format!("term={term} oldPid={main_pid} newPid={}", new_pid.unwrap_or(0)),
                );
                return StopOutcome {
                    ok: true,
                    rounds: Some(round),
                    new_pid,
                    keep_held: true,
                    release_keep: Some(release_keep),
                    ..Default::default()
                };
            }
            if detect_native_direct_pane(&g) && !interrupted {
                interrupted = true;
                let _ = deps.signal(main_pid, "SIGKILL");
                on_log("keep 停旧复发 SIGKILL", &format!("term={term} mainPid={main_pid}"));
            }
        }
        if deps.now_ms() >= deadline {
            let main_alive = deps.pid_alive(main_pid, &proc_root);
            release_keep();
            return StopOutcome {
                ok: false,
                pre_stop_fail: Some(main_alive),
                reason: Some(format!(
                    "native_direct_pane keep 停旧超时（主进程 {main_pid} {}）",
                    if main_alive { "仍存活" } else { "已死但 shell 未补出" }
                )),
                code: Some("native_direct_pane".to_string()),
                ..Default::default()
            };
        }
        if !deps.sleep_interruptible_ms(deps.poll_ms()) {
            release_keep();
            return StopOutcome {
                ok: false,
                pre_stop_fail: Some(true),
                reason: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
                code: Some(WORKER_SIGNAL_ABORT_CODE.to_string()),
                ..Default::default()
            };
        }
    }
}

/// JS `stopOldForeground(deps, term, fgPid, termMainPid, onLog, fgArgv)`
/// (rotate.mjs:2427).
pub fn stop_old_foreground(
    deps: &RotateDeps,
    term: &str,
    fg_pid: Option<i64>,
    term_main_pid: Option<i64>,
    on_log: &LogFn,
    fg_argv: Option<&str>,
) -> StopOutcome {
    let fg_argv_str = fg_argv.unwrap_or("");
    if detect_native_direct_pane(&fabricated_obs(term_main_pid, fg_pid, fg_argv_str)) {
        on_log(
            "检测到原生直起面板（native_direct_pane），走 keep 停旧",
            &format!(
                "pid={} argv={}",
                term_main_pid.unwrap_or(0),
                fg_argv_str.chars().take(60).collect::<String>()
            ),
        );
        let kept = stop_native_direct_via_keep(deps, term, term_main_pid.unwrap_or(0), on_log);
        if !kept.ok {
            return StopOutcome {
                ok: false,
                code: Some("native_direct_pane".to_string()),
                reason: kept.reason,
                pre_stop_fail: Some(kept.pre_stop_fail == Some(true)),
                ..Default::default()
            };
        }
        return StopOutcome {
            ok: true,
            rounds: kept.rounds,
            keep_held: true,
            release_keep: kept.release_keep,
            new_pid: kept.new_pid,
            ..Default::default()
        };
    }
    let proc_root = deps.proc_root_path();
    let get_descendants = |pid: i64, deps: &RotateDeps| -> Vec<i64> {
        match &deps.list_descendant_pids {
            Some(f) => f(pid, &proc_root),
            None => list_descendant_pids(pid, &proc_root),
        }
    };
    let mut tracked: HashSet<i64> = HashSet::new();
    let signal_subtree = |pid: Option<i64>,
                          sig: &str,
                          cur_argv: &str,
                          deps: &RotateDeps,
                          tracked: &mut HashSet<i64>,
                          on_log: &LogFn| {
        let Some(pid) = pid.filter(|p| *p != 0) else {
            return;
        };
        if Some(pid) == term_main_pid {
            return;
        }
        if is_shell_fg(cur_argv) {
            for k in get_descendants(pid, deps) {
                if Some(k) == term_main_pid || k == pid {
                    continue;
                }
                tracked.insert(k);
                if deps.pid_alive(k, &proc_root) {
                    let _ = deps.signal(k, sig);
                    on_log(
                        &format!("停旧包装壳子引擎 {sig}"),
                        &format!("wrapperPid={pid} childPid={k}"),
                    );
                }
            }
        }
        if deps.pid_alive(pid, &proc_root) {
            let _ = deps.signal(pid, sig);
        }
    };

    let _ = deps.hc_call(&["interrupt".to_string(), term.to_string()], 15_000);
    signal_subtree(fg_pid, "SIGTERM", fg_argv_str, deps, &mut tracked, on_log);
    let deadline = deps.now_ms() + deps.stop_timeout_ms();
    let mut round: i64 = 0;
    loop {
        round += 1;
        let g = deps.hc_get_obs(term);
        if g.error {
            return StopOutcome {
                ok: false,
                reason: Some(format!("终端失联（{}）", g.error_display())),
                ..Default::default()
            };
        }
        if detect_native_direct_pane(&g) {
            on_log(
                "停旧中检测到原生直起面板，转 keep 停旧",
                &format!(
                    "pid={} argv={}",
                    g.pid.unwrap_or(0),
                    g.argv_text().chars().take(60).collect::<String>()
                ),
            );
            let kept = stop_native_direct_via_keep(deps, term, g.pid.unwrap_or(0), on_log);
            if !kept.ok {
                return StopOutcome {
                    ok: false,
                    code: Some("native_direct_pane".to_string()),
                    reason: kept.reason,
                    pre_stop_fail: Some(kept.pre_stop_fail == Some(true)),
                    ..Default::default()
                };
            }
            return StopOutcome {
                ok: true,
                rounds: Some(round),
                keep_held: true,
                release_keep: kept.release_keep,
                new_pid: kept.new_pid,
                ..Default::default()
            };
        }
        let fg_is_main_shell = matches!((g.fg_pid, g.pid), (Some(f), Some(p)) if f == p);
        let any_tracked_alive = tracked.iter().any(|k| deps.pid_alive(*k, &proc_root));
        let fg_dead_or_null = match g.fg_pid {
            None => true,
            Some(f) => !deps.pid_alive(f, &proc_root),
        };
        let back_to_shell = !any_tracked_alive
            && (fg_is_main_shell || (is_shell_fg(&g.fg_argv) && fg_dead_or_null));
        if back_to_shell {
            return StopOutcome {
                ok: true,
                rounds: Some(round),
                ..Default::default()
            };
        }
        if round == 5 {
            let _ = deps.hc_call(
                &["keys".to_string(), term.to_string(), "ctrl+c".to_string()],
                5_000,
            );
        }
        if round == 10 {
            for k in tracked.clone() {
                if Some(k) != g.pid && deps.pid_alive(k, &proc_root) {
                    let _ = deps.signal(k, "SIGKILL");
                    on_log("停旧升级 SIGKILL（包装壳子引擎）", &format!("childPid={k}"));
                }
            }
            if let Some(fpid) = g.fg_pid.filter(|f| *f != 0)
                && deps.pid_alive(fpid, &proc_root) && Some(fpid) != g.pid {
                    signal_subtree(Some(fpid), "SIGKILL", &g.fg_argv.clone(), deps, &mut tracked, on_log);
                    on_log("停旧升级 SIGKILL", &format!("fgPid={fpid}"));
                }
        }
        if deps.now_ms() >= deadline {
            let any_old_alive = fg_pid.is_some_and(|f| deps.pid_alive(f, &proc_root))
                || tracked.iter().any(|k| deps.pid_alive(*k, &proc_root));
            let fg_slice: String = g.fg_argv.chars().take(40).collect();
            return StopOutcome {
                ok: false,
                pre_stop_fail: Some(any_old_alive),
                reason: Some(format!(
                    "停旧超时（{}：{fg_slice}）",
                    if any_old_alive { "旧进程仍存活" } else { "旧进程已停但 shell 未补出" }
                )),
                ..Default::default()
            };
        }
        deps.sleep_ms(deps.poll_ms());
    }
}

// ---------------------------------------------------------------------------
// Capture new native id (rotate.mjs:2511-2556)
// ---------------------------------------------------------------------------

/// Capture outcome (JS `{ok, id|reason}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureOutcome {
    /// Whether a new id was captured.
    pub ok: bool,
    /// Captured id.
    pub id: Option<String>,
    /// Failure reason.
    pub reason: Option<String>,
}

/// Default argv id extraction (JS `extractIdFromArgv` subset):
/// spec `argvIdRegex` capture 1, else the subcommand/flag token
/// heuristic from engines.mjs.
pub fn extract_id_from_argv_default(engine: &str, fg_argv: &str) -> Option<String> {
    let spec = get_engine_spec(engine)?;
    if fg_argv.is_empty() {
        return None;
    }
    // C1475 §1.4: subcommand engines (`codex resume <flags> <id>`)
    // follow engines.mjs `extractIdFromArgv` (1348-1397) — scan for
    // the subcommand word skipping valued flags, then skip valued
    // flags after it (`-m <model>`, `-c <k=v>`, `--model=<v>` needs
    // no skip, `--last`/`--all` poison the positional) so the first
    // real positional token is the id, flags with values included.
    if let Some(sa) = &spec.session_arg
        && sa.kind == "subcommand"
    {
        let word = sa.word.clone().unwrap_or_else(|| "resume".to_string());
        let value_flags: std::collections::HashSet<&str> =
            sa.value_flags.iter().map(String::as_str).collect();
        let valid_token = |tok: &str| -> bool {
            !tok.is_empty()
                && tok
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        };
        let tokens = codinghub_engines::tokenize_argv(fg_argv);
        let mut sub_idx: Option<usize> = None;
        let mut i = 0usize;
        while i < tokens.len() {
            let tok = tokens[i].as_str();
            if tok == "--" {
                if tokens.get(i + 1).is_some_and(|n| n == &word) {
                    sub_idx = Some(i + 1);
                }
                break;
            }
            if tok.starts_with('-') {
                if !tok.contains('=') && value_flags.contains(tok) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            if tok == word {
                sub_idx = Some(i);
                break;
            }
            i += 1;
        }
        if let Some(start) = sub_idx {
            let mut saw_skip_positional = false;
            let mut j = start + 1;
            while j < tokens.len() {
                let tok = tokens[j].as_str();
                if tok == "--" {
                    if let Some(next) = tokens.get(j + 1)
                        && valid_token(next)
                    {
                        return Some(next.trim().to_string());
                    }
                    break;
                }
                if tok.starts_with('-') {
                    if tok == "--last" || tok == "--all" {
                        saw_skip_positional = true;
                    }
                    if !tok.contains('=') && value_flags.contains(tok) {
                        j += 1;
                    }
                    j += 1;
                    continue;
                }
                if saw_skip_positional {
                    break;
                }
                if valid_token(tok) {
                    return Some(tok.trim().to_string());
                }
                break;
            }
            // Subcommand present but no usable positional: the
            // regex below must not resurrect a flag value as the id.
            return None;
        }
    }
    if let Some(pattern) = &spec.argv_id_regex
        && let Ok(re) = regex::Regex::new(pattern)
            && let Some(caps) = re.captures(fg_argv)
                && let Some(m) = caps.get(1) {
                    let id = m.as_str().trim();
                    if !id.is_empty() {
                        return Some(id.to_string());
                    }
                }
    // C1448 §4.3: `codex resume <id>` subcommand form — the token
    // after `resume` is the native id even when it is not a UUID
    // (the regex above requires UUID-shaped codex ids).
    if engine == "codex" {
        let tokens = codinghub_engines::tokenize_argv(fg_argv);
        for (i, tok) in tokens.iter().enumerate() {
            if tok == "resume"
                && let Some(next) = tokens.get(i + 1)
                    && !next.starts_with('-')
                    && !next.trim().is_empty()
            {
                return Some(next.trim().to_string());
            }
        }
    }
    None
}

/// Bare session id for comparison (C1490 §V.3): kimi ids
/// circulate with and without the `session_` prefix across
/// stores, so every kimi comparison strips it first. Other
/// engines compare trimmed verbatim.
fn bare_session_id(engine: &str, id: &str) -> String {
    let trimmed = id.trim();
    if engine == "kimi" {
        trimmed
            .strip_prefix("session_")
            .unwrap_or(trimmed)
            .to_string()
    } else {
        trimmed.to_string()
    }
}

/// Prefix-insensitive session-id equality (C1490 §V.3).
fn session_ids_match(engine: &str, a: &str, b: &str) -> bool {
    bare_session_id(engine, a) == bare_session_id(engine, b)
}

/// Whether `cand` is in the pre-launch snapshot, comparing bare
/// forms for kimi (C1490 §V.3).
fn session_id_excluded(
    engine: &str,
    cand: &str,
    exclude_ids: Option<&HashSet<String>>,
) -> bool {
    let Some(set) = exclude_ids else {
        return false;
    };
    if set.contains(cand) {
        return true;
    }
    engine == "kimi"
        && set
            .iter()
            .any(|excluded| session_ids_match(engine, cand, excluded))
}

/// JS `captureNewNativeId(deps, term, engine, oldNativeId, cwd, onLog, excludeIds)`
/// (rotate.mjs:2511).
pub fn capture_new_native_id(
    deps: &RotateDeps,
    term: &str,
    engine: &str,
    old_native_id: Option<&str>,
    cwd: &Path,
    on_log: &LogFn,
    exclude_ids: Option<&HashSet<String>>,
) -> CaptureOutcome {
    let started_at = deps.now_ms();
    let timeout_ms = deps.new_id_timeout_ms();
    let deadline = started_at + timeout_ms;
    let heartbeat_ms: i64 = 30_000;
    let mut last_heartbeat_at = started_at;
    let mut polls: i64 = 0;
    let mut seen_skipped: HashSet<String> = HashSet::new();
    let mut last_how = String::new();
    let limit_label = if timeout_ms >= 1000 {
        format!("{}s", (timeout_ms as f64 / 1000.0).round() as i64)
    } else {
        format!("{timeout_ms}ms")
    };
    on_log(
        "等待新原生 ID",
        &format!("开始轮询（engine={engine}，上限={limit_label}）"),
    );
    loop {
        polls += 1;
        let g = deps.hc_get_obs(term);
        if !g.error {
            let proc_root = deps.proc_root_path();
            let raw_argv: Vec<String> = g.fg_argv.split_ascii_whitespace().map(str::to_string).collect();
            let (eff_pid, eff_toks) =
                crate::fg_agent::resolve_effective_fg(&proc_root, g.fg_pid, g.pid, &raw_argv);
            let eff_argv = eff_toks.join(" ");
            let mut id: Option<String> = match &deps.extract_id_from_argv {
                Some(f) => f(engine, &eff_argv),
                None => extract_id_from_argv_default(engine, &eff_argv),
            };
            let mut fg_session_exact = false;
            if id.is_none() && (eff_pid.is_some() || g.pid.is_some()) {
                let mut g_eff = g.clone();
                g_eff.fg_pid = eff_pid;
                g_eff.fg_argv = eff_argv.clone();
                let ctx = LookupNativeIdCtx {
                    pid: eff_pid,
                    fg_pid: eff_pid,
                    term_pid: g.pid,
                    cwd: g.cwd.clone().map(PathBuf::from).or_else(|| Some(cwd.to_path_buf())),
                    fg_argv: eff_argv,
                    home: g
                        .labels
                        .get("agent_panel.account_home")
                        .map(PathBuf::from),
                    proc_root: Some(proc_root),
                };
                if let Some(fg_id) = read_claude_fg_session_id(engine, &g_eff, &ctx, deps) {
                    last_how = "claude_fg_pid_session_file".to_string();
                    id = Some(fg_id);
                    fg_session_exact = true;
                } else if let Some(f) = &deps.lookup_native_id {
                    let look = f(engine, &ctx);
                    last_how = look.how.clone().unwrap_or_default();
                    id = look.native_id;
                }
                // C1475 §1.1-1.3: strict lookup miss falls back to
                // the JS `lookupNativeIdByEngine` cwd routes
                // (codex rollout first-line cwd, pi cwd slug dir,
                // kimi loose lock + index, opencode sqlite cwd,
                // agy summaries/head) with the seat's own account
                // home ahead of the host home.
                if id.is_none()
                    && let Some(cwd_path) = ctx.cwd.as_ref()
                    && !cwd_path.as_os_str().is_empty()
                {
                    let fb = lookup_native_id_by_cwd_default(engine, &ctx, deps);
                    if let Some(fb_id) = fb.native_id {
                        // C1490 §V.5: a by-directory hit is only
                        // trusted when it is the *single* new
                        // candidate — cross-check against the full
                        // listing (minus old id and the pre-launch
                        // snapshot). Multiple new candidates mean
                        // guessing; refuse here, keep polling, and
                        // time out into rotating_blocked upstream
                        // exactly like the listing fallback below.
                        let list_ctx = ListSessionsCtx {
                            pid: g.pid,
                            fg_pid: g.fg_pid,
                            term_pid: g.pid,
                            cwd: g.cwd.clone().map(PathBuf::from).or_else(|| Some(cwd.to_path_buf())),
                            fg_argv: g.fg_argv.clone(),
                            home: g
                                .labels
                                .get("agent_panel.account_home")
                                .map(PathBuf::from),
                            proc_root: Some(deps.proc_root_path()),
                            native_id: None,
                        };
                        let listed = match &deps.list_engine_session_ids {
                            Some(f) => f(engine, &list_ctx),
                            None => list_engine_session_ids_default(engine, &list_ctx, deps),
                        };
                        let mut new_candidates: Vec<String> = Vec::new();
                        for cand in listed {
                            let cand = cand.trim();
                            if cand.is_empty()
                                || cand == "?"
                                || cand == "—"
                                || old_native_id
                                    .is_some_and(|old| session_ids_match(engine, cand, old))
                                || session_id_excluded(engine, cand, exclude_ids)
                            {
                                continue;
                            }
                            if !new_candidates
                                .iter()
                                .any(|c| session_ids_match(engine, c, cand))
                            {
                                new_candidates.push(cand.to_string());
                            }
                        }
                        if new_candidates.len() > 1 {
                            last_how = "by_cwd_ambiguous".to_string();
                        } else {
                            last_how = fb.how.clone().unwrap_or_default();
                            id = Some(fb_id);
                        }
                    }
                }
            }
            // C1448 §4.3: authoritative process/dir reverse lookup
            // (argv + lookup_native_id above) wins; the engine
            // session listing is only a fallback when both miss.
            if id.is_none() {
                let list_ctx = ListSessionsCtx {
                    pid: g.pid,
                    fg_pid: g.fg_pid,
                    term_pid: g.pid,
                    cwd: g.cwd.clone().map(PathBuf::from).or_else(|| Some(cwd.to_path_buf())),
                    fg_argv: g.fg_argv.clone(),
                    home: g
                        .labels
                        .get("agent_panel.account_home")
                        .map(PathBuf::from),
                    proc_root: Some(deps.proc_root_path()),
                    native_id: None,
                };
                let listed = match &deps.list_engine_session_ids {
                    Some(f) => f(engine, &list_ctx),
                    None => list_engine_session_ids_default(engine, &list_ctx, deps),
                };
                // C1475 §1.2: never blind-pick the first non-old
                // listing entry — history may contain several.
                // Only an unambiguous single new candidate (listed
                // minus old id minus the pre-launch snapshot) is
                // accepted; ambiguity keeps polling and ultimately
                // times out into rotating_blocked upstream rather
                // than guessing a session.
                let mut candidates: Vec<String> = Vec::new();
                for cand in listed {
                    let cand = cand.trim();
                    // C1490 §V.3: kimi comparisons strip the
                    // `session_` prefix on both sides (old id and
                    // snapshot), so a prefixed twin never slips
                    // through as a "new" candidate.
                    let is_old = old_native_id
                        .is_some_and(|old| session_ids_match(engine, cand, old));
                    if cand.is_empty()
                        || cand == "?"
                        || cand == "—"
                        || is_old
                        || session_id_excluded(engine, cand, exclude_ids)
                    {
                        continue;
                    }
                    if !candidates
                        .iter()
                        .any(|c| session_ids_match(engine, c, cand))
                    {
                        candidates.push(cand.to_string());
                    }
                }
                if candidates.len() == 1 {
                    id = candidates.into_iter().next();
                    last_how = "session_listing_fallback".to_string();
                } else if candidates.len() > 1 {
                    last_how = "session_listing_ambiguous".to_string();
                }
            }
            if let Some(id_val) = &id {
                // C1490 §V.3: kimi old/exclude comparisons go
                // through the bare form, and the accepted id is
                // returned bare (the canonical kimi form every
                // other store here already normalizes to).
                let usable = !id_val.is_empty()
                    && id_val != "?"
                    && id_val != "—"
                    && !old_native_id
                        .is_some_and(|old| session_ids_match(engine, id_val, old))
                    && !session_id_excluded(engine, id_val, exclude_ids);
                if usable {
                    // C1501 §II.1: sole-exit multi-candidate
                    // verification — whichever route produced the
                    // candidate (argv, the production main lookup
                    // incl. its same-directory-most-recent route,
                    // the by-cwd fallback, or the listing
                    // fallback), accepting it requires the
                    // same-directory/full listing to hold at most
                    // one new candidate (minus old id minus the
                    // pre-launch snapshot). More than one new
                    // candidate is ambiguity: refuse to guess,
                    // keep polling, and time out so upstream
                    // lands in `rotating_blocked`. An empty
                    // listing proves nothing either way and never
                    // vetoes an authoritative-route hit.
                    let exit_list_ctx = ListSessionsCtx {
                        pid: g.pid,
                        fg_pid: g.fg_pid,
                        term_pid: g.pid,
                        cwd: g.cwd.clone().map(PathBuf::from).or_else(|| Some(cwd.to_path_buf())),
                        fg_argv: g.fg_argv.clone(),
                        home: g
                            .labels
                            .get("agent_panel.account_home")
                            .map(PathBuf::from),
                        proc_root: Some(deps.proc_root_path()),
                        native_id: None,
                    };
                    let listed = match &deps.list_engine_session_ids {
                        Some(f) => f(engine, &exit_list_ctx),
                        None => list_engine_session_ids_default(engine, &exit_list_ctx, deps),
                    };
                    let mut new_candidates: Vec<String> = Vec::new();
                    for cand in listed {
                        let cand = cand.trim();
                        if cand.is_empty()
                            || cand == "?"
                            || cand == "—"
                            || old_native_id
                                .is_some_and(|old| session_ids_match(engine, cand, old))
                            || session_id_excluded(engine, cand, exclude_ids)
                        {
                            continue;
                        }
                        if !new_candidates
                            .iter()
                            .any(|c| session_ids_match(engine, c, cand))
                        {
                            new_candidates.push(cand.to_string());
                        }
                    }
                    if !fg_session_exact && new_candidates.len() > 1 {
                        let short: String = id_val.chars().take(12).collect();
                        last_how = "multi_candidate_ambiguous".to_string();
                        on_log(
                            "等待新原生 ID",
                            &format!(
                                "多候选歧义拒绝猜测（candidates={}，id={short}…）",
                                new_candidates.len()
                            ),
                        );
                    } else {
                        let elapsed = (deps.now_ms() - started_at).max(0);
                        let short: String = id_val.chars().take(12).collect();
                        on_log(
                            "等待新原生 ID",
                            &format!("完成（polls={polls}，elapsed={elapsed}ms，id={short}…）"),
                        );
                        return CaptureOutcome {
                            ok: true,
                            id: Some(bare_session_id(engine, id_val)),
                            reason: None,
                        };
                    }
                }
                if session_id_excluded(engine, id_val, exclude_ids)
                    && seen_skipped.insert(id_val.clone())
                {
                    let short: String = id_val.chars().take(12).collect();
                    on_log(
                        "跳过目标引擎既有旧会话 ID",
                        &format!("{short}…（I-086 跨引擎快照排除）"),
                    );
                }
            }
        }
        let now_ms = deps.now_ms();
        if now_ms >= deadline {
            let elapsed = (now_ms - started_at).max(0);
            let reason = if last_how.is_empty() {
                "捕获新原生 ID 超时".to_string()
            } else {
                format!("捕获新原生 ID 超时（最后反查：{last_how}）")
            };
            on_log(
                "等待新原生 ID",
                &format!("超时（polls={polls}，elapsed={elapsed}ms，reason={reason}）"),
            );
            return CaptureOutcome {
                ok: false,
                id: None,
                reason: Some(reason),
            };
        }
        if now_ms - last_heartbeat_at >= heartbeat_ms {
            last_heartbeat_at = now_ms;
            let elapsed = (now_ms - started_at).max(0);
            on_log(
                "等待新原生 ID",
                &format!("轮询中（polls={polls}，elapsed={elapsed}ms）"),
            );
        }
        if !deps.sleep_interruptible_ms(deps.poll_ms()) {
            on_log(WORKER_SIGNAL_ABORT_CODE, WORKER_SIGNAL_ABORT_REASON);
            return CaptureOutcome {
                ok: false,
                id: None,
                reason: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
            };
        }
    }
}

// ---------------------------------------------------------------------------
// Session storage defaults (engines.mjs subset: measure/resolve/list)
// ---------------------------------------------------------------------------

fn expand_tilde_path(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn collect_files_recursive(dir: &Path, suffix: &str, max_depth: usize, out: &mut Vec<PathBuf>) {
    if max_depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, suffix, max_depth - 1, out);
        } else if entry.file_name().to_string_lossy().ends_with(suffix) {
            out.push(path);
        }
    }
}

fn latest_by_mtime(files: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(PathBuf, i64)> = None;
    for f in files {
        let mtime = std::fs::metadata(f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        match &best {
            Some((_, bm)) if *bm >= mtime => {}
            _ => best = Some((f.clone(), mtime)),
        }
    }
    best.map(|(p, _)| p)
}

fn stat_size(path: &Path) -> Option<i64> {
    std::fs::metadata(path).ok().map(|m| m.len() as i64)
}

fn format_mb_label(bytes: i64) -> String {
    format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
}

/// Default transcript-path resolution (JS `resolveSessionTranscriptPath`
/// subset for agy/claude/codex/pi/kimi stores).
pub fn resolve_session_transcript_path_default(
    engine: &str,
    native_id: &str,
    home: Option<&Path>,
    config_dir: Option<&Path>,
    deps: &RotateDeps,
) -> Option<PathBuf> {
    if native_id.is_empty() || native_id == "?" || native_id == "—" {
        return None;
    }
    let spec = get_engine_spec(engine)?;
    let store = spec.session_store.clone()?;
    let home = home.map(Path::to_path_buf).unwrap_or_else(|| deps.home_dir_path());
    let with_home = |raw: &str| expand_tilde_path(raw, &home);
    if engine == "agy" {
        let conv_dir = store
            .get("conversationsDir")
            .and_then(Value::as_str)
            .map(&with_home)
            .unwrap_or_else(|| home.join(".gemini").join("antigravity-cli").join("conversations"));
        let root = conv_dir.parent()?.to_path_buf();
        let f = root
            .join("brain")
            .join(native_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        return f.exists().then_some(f);
    }
    let store_type = store.get("type").and_then(Value::as_str).unwrap_or("");
    if store_type == "claudeJson" {
        let pdir = if let Some(cfg) = config_dir {
            cfg.join("projects")
        } else {
            store
                .get("projectsDir")
                .and_then(Value::as_str)
                .map(&with_home)
                .unwrap_or_else(|| home.join(".claude").join("projects"))
        };
        let Ok(entries) = std::fs::read_dir(&pdir) else {
            return None;
        };
        for entry in entries.flatten() {
            let f = entry.path().join(format!("{native_id}.jsonl"));
            if f.exists() {
                return Some(f);
            }
        }
        return None;
    }
    if store_type == "codexRollout" || store_type == "piSessions" {
        let sessions_dir = store
            .get("sessionsDir")
            .and_then(Value::as_str)
            .map(&with_home)?;
        let mut files: Vec<PathBuf> = Vec::new();
        collect_files_recursive(&sessions_dir, ".jsonl", 8, &mut files);
        let filtered: Vec<PathBuf> = files
            .into_iter()
            .filter(|f| f.to_string_lossy().contains(native_id))
            .collect();
        return latest_by_mtime(&filtered);
    }
    if store_type == "kimiWire" {
        let sessions_dir = store
            .get("sessionsDir")
            .and_then(Value::as_str)
            .map(with_home)?;
        let mut files: Vec<PathBuf> = Vec::new();
        collect_files_recursive(&sessions_dir, "wire.jsonl", 8, &mut files);
        let filtered: Vec<PathBuf> = files
            .into_iter()
            .filter(|f| f.to_string_lossy().contains(native_id))
            .collect();
        return latest_by_mtime(&filtered);
    }
    None
}

/// Default storage measurement (JS `measureSessionStorage` subset).
pub fn measure_session_storage_default(
    engine: &str,
    ctx: &ListSessionsCtx,
    deps: &RotateDeps,
) -> StorageInfo {
    let native_id = ctx.native_id.clone().unwrap_or_default();
    let id_ok = !native_id.is_empty() && native_id != "?" && native_id != "—";
    if engine == "agy" {
        if !id_ok {
            return StorageInfo::default();
        }
        let home = ctx.home.clone().unwrap_or_else(|| deps.home_dir_path());
        let spec = get_engine_spec("agy");
        let conv_dir = spec
            .and_then(|s| s.session_store.as_ref())
            .and_then(|store| store.get("conversationsDir"))
            .and_then(Value::as_str)
            .map(|raw| expand_tilde_path(raw, &home))
            .unwrap_or_else(|| home.join(".gemini").join("antigravity-cli").join("conversations"));
        let root = conv_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(".gemini").join("antigravity-cli"));
        let db_path = root.join("conversations").join(format!("{native_id}.db"));
        let db_bytes = stat_size(&db_path).map(|b| b + stat_size(&PathBuf::from(format!("{}-wal", db_path.display()))).unwrap_or(0));
        let jsonl_path = root
            .join("brain")
            .join(&native_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        let jsonl_bytes = stat_size(&jsonl_path);
        let mut parts: Vec<String> = Vec::new();
        if let Some(b) = jsonl_bytes {
            parts.push(format_mb_label(b));
        }
        if let Some(b) = db_bytes {
            parts.push(format!("DB {}", format_mb_label(b)));
        }
        return StorageInfo {
            jsonl_path: jsonl_bytes.map(|_| jsonl_path),
            jsonl_bytes,
            db_path: db_bytes.map(|_| db_path),
            db_bytes,
            rss_mb: None,
            display_label: if parts.is_empty() { None } else { Some(parts.join(" / ")) },
        };
    }
    if matches!(engine, "claude" | "codex" | "pi" | "kimi") {
        if !id_ok {
            return StorageInfo::default();
        }
        let f = resolve_session_transcript_path_default(engine, &native_id, ctx.home.as_deref(), None, deps);
        let bytes = f.as_ref().and_then(|p| stat_size(p));
        return StorageInfo {
            jsonl_path: if bytes.is_none() { None } else { f },
            jsonl_bytes: bytes,
            display_label: bytes.map(format_mb_label),
            ..Default::default()
        };
    }
    if engine == "zcode" {
        let rss_mb = ctx.fg_pid.and_then(|pid| {
            let text = std::fs::read_to_string(ctx.proc_root.clone().unwrap_or_else(|| PathBuf::from("/proc")).join(pid.to_string()).join("status")).ok()?;
            let kb: f64 = text
                .lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())?;
            Some(kb / 1024.0)
        });
        return StorageInfo {
            rss_mb,
            display_label: rss_mb.map(|mb| format!("{mb:.0} MB")),
            ..Default::default()
        };
    }
    StorageInfo::default()
}

/// Seat-first home candidates for session-store lookups (C1475
/// §1.3): the explicitly carried home (callers pass the seat's
/// account home there), then each candidate pid's `HOME` from its
/// proc environ (an isolated seat process carries its account home
/// there), then the deps host home last. Deduped, order preserved.
fn collect_session_homes(
    explicit: Option<&Path>,
    pids: &[i64],
    proc_root: &Path,
    deps: &RotateDeps,
) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !homes.contains(&p) {
            homes.push(p);
        }
    };
    if let Some(h) = explicit {
        push(h.to_path_buf());
    }
    for pid in pids {
        if *pid > 0
            && let Some(home) = deps.read_proc_env(*pid, "HOME", proc_root)
            && !home.trim().is_empty()
        {
            push(PathBuf::from(home.trim()));
        }
    }
    push(deps.home_dir_path());
    homes
}

/// Expand a `~`-relative store path under every candidate home.
fn expand_store_path(raw: &str, homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for home in homes {
        let p = expand_tilde_path(raw, home);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn sqlite_safe_ident_surgery(name: &str) -> Option<String> {
    if !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        Some(format!("\"{name}\""))
    } else {
        None
    }
}

fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Read at most `max_bytes` from the head of `path` as lossy text.
fn read_head_text(path: &Path, max_bytes: usize) -> String {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = vec![0u8; max_bytes];
    let Ok(n) = f.read(&mut buf) else {
        return String::new();
    };
    String::from_utf8_lossy(&buf[..n]).to_string()
}

/// JS `piCwdSlug(cwd)`: `--<cwd with leading slash stripped and
/// `/`, `\`, `:` folded to `-`>--`.
fn pi_cwd_slug(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy().to_string();
    let trimmed = raw.trim_start_matches(['/', '\\']);
    let folded: String = trimmed
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c })
        .collect();
    format!("--{folded}--")
}

/// JS `piSessionIdFromFile`: `_<uuid>.jsonl` filename tail, else
/// the first-line `{type:"session", id}` header.
fn pi_session_id_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().to_string();
    if let Some(stem) = name.strip_suffix(".jsonl")
        && let Some((_, tail)) = stem.rsplit_once('_')
        && !tail.is_empty()
        && tail
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        && tail.len() >= 8
    {
        // Prefer a UUID-shaped tail; fall through to the header
        // for non-UUID stems only when the tail cannot be a session
        // id at all (handled by the header check below).
        let uuid_shaped = tail.len() == 36
            && tail
                .chars()
                .filter(|c| *c == '-')
                .count()
                == 4;
        if uuid_shaped {
            return Some(tail.to_string());
        }
    }
    let head = read_head_text(path, 4096);
    let first = head.lines().next()?;
    let value: Value = serde_json::from_str(first.trim()).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    value
        .get("id")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Default engine session-id listing (JS `listEngineSessionIds`
/// subset over the bundled session stores).
/// Directory spellings to try against an opencode-class sqlite
/// `directory` column (C1490 §V.4): the canonical realpath first
/// (sessions are recorded under the real directory), then the raw
/// cwd spelling for legacy rows. Deduped.
fn sqlite_directory_candidates(cwd: &Path) -> Vec<String> {
    let raw = cwd.to_string_lossy().to_string();
    let real = codinghub_project::test_guard::safe_realpath(cwd)
        .to_string_lossy()
        .to_string();
    let mut out = vec![real];
    if !out.contains(&raw) {
        out.push(raw);
    }
    out
}

fn claude_config_dirs(homes: &[PathBuf], pids: &[i64], proc_root: &Path, deps: &RotateDeps) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for &pid in pids {
        if pid > 0 && let Some(c) = deps.read_proc_env(pid, "CLAUDE_CONFIG_DIR", proc_root) {
            let p = PathBuf::from(c.trim());
            if !p.as_os_str().is_empty() && !dirs.contains(&p) { dirs.push(p); }
        }
    }
    if dirs.is_empty() && let Some(c) = deps.env.get("CLAUDE_CONFIG_DIR") {
        let c = c.trim();
        if !c.is_empty() { dirs.push(PathBuf::from(c)); }
    }
    if dirs.is_empty() {
        for h in homes {
            let p = h.join(".claude");
            if !dirs.contains(&p) { dirs.push(p); }
        }
    }
    dirs
}

fn claude_cwd_slug(cwd: &Path) -> String {
    cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn read_claude_fg_session_id(engine: &str, g: &RotateTermObs, ctx: &LookupNativeIdCtx, deps: &RotateDeps) -> Option<String> {
    let fg_pid = g.fg_pid.filter(|p| *p > 0)?;
    let store_type = get_engine_spec(engine)?.session_store.as_ref()?.get("type")?.as_str()?;
    if store_type != "claudeJson" { return None; }
    let proc_root = ctx.proc_root.clone().unwrap_or_else(|| deps.proc_root_path());
    let homes = collect_session_homes(ctx.home.as_deref(), &[fg_pid], &proc_root, deps);
    for cfg in claude_config_dirs(&homes, &[fg_pid], &proc_root, deps) {
        let Ok(text) = std::fs::read_to_string(cfg.join("sessions").join(format!("{fg_pid}.json"))) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        if let Some(sid) = v.get("sessionId").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(sid.to_string());
        }
    }
    None
}

pub fn list_engine_session_ids_default(
    engine: &str,
    ctx: &ListSessionsCtx,
    deps: &RotateDeps,
) -> Vec<String> {
    let proc_root = ctx
        .proc_root
        .clone()
        .unwrap_or_else(|| deps.proc_root_path());
    let pids = [
        ctx.pid.unwrap_or(0),
        ctx.fg_pid.unwrap_or(0),
        ctx.term_pid.unwrap_or(0),
    ];
    // C1475 §1.3: seat account home first (explicit ctx.home, then
    // proc-environ HOME of the seat processes), host home last.
    let homes = collect_session_homes(ctx.home.as_deref(), &pids, &proc_root, deps);
    let Some(spec) = get_engine_spec(engine) else {
        return Vec::new();
    };
    let store = spec.session_store.clone().unwrap_or(Value::Null);
    let store_type = store.get("type").and_then(Value::as_str).unwrap_or("");
    let mut out: Vec<String> = Vec::new();
    let push = |id: String, out: &mut Vec<String>| {
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    };
    match store_type {
        "claudeJson" => {
            let cfg_dirs = claude_config_dirs(&homes, &pids, &proc_root, deps);
            let raw = store.get("projectsDir").and_then(Value::as_str).unwrap_or("~/.claude/projects");
            let mut pdirs: Vec<PathBuf> = cfg_dirs.iter().map(|d| d.join("projects")).collect();
            if pdirs.is_empty() { pdirs = expand_store_path(raw, &homes); }
            let slug = ctx.cwd.as_deref().filter(|p| !p.as_os_str().is_empty()).map(claude_cwd_slug);
            for pdir in pdirs {
                let target_dirs: Vec<PathBuf> = match &slug {
                    Some(s) => vec![pdir.join(s)],
                    None => std::fs::read_dir(&pdir).into_iter().flatten().flatten().map(|e| e.path()).collect(),
                };
                for dir in target_dirs {
                    if let Ok(files) = std::fs::read_dir(&dir) {
                        for f in files.flatten() {
                            if let Some(stem) = f.file_name().to_string_lossy().strip_suffix(".jsonl") {
                                push(stem.to_string(), &mut out);
                            }
                        }
                    }
                }
            }
        }
        "agyDb" => {
            let raw = store
                .get("conversationsDir")
                .and_then(Value::as_str)
                .unwrap_or("~/.gemini/antigravity-cli/conversations");
            for dir in expand_store_path(raw, &homes) {
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for f in entries.flatten() {
                        let name = f.file_name().to_string_lossy().to_string();
                        if let Some(stem) = name.strip_suffix(".db") {
                            push(stem.to_string(), &mut out);
                        }
                    }
                }
            }
        }
        "codexRollout" | "piSessions" => {
            let Some(raw_sessions) = store.get("sessionsDir").and_then(Value::as_str) else {
                return out;
            };
            let mut dirs = expand_store_path(raw_sessions, &homes);
            if store_type == "codexRollout" {
                // JS I-111: CODEX_HOME sessions from the session
                // process environ join the candidate union.
                for pid in pids {
                    if pid > 0
                        && let Some(ch) =
                            deps.read_proc_env(pid, "CODEX_HOME", &proc_root)
                        && !ch.trim().is_empty()
                    {
                        let d = PathBuf::from(ch.trim()).join("sessions");
                        if !dirs.contains(&d) {
                            dirs.push(d);
                        }
                    }
                }
            }
            let mut seen_files: Vec<PathBuf> = Vec::new();
            for sessions_dir in &dirs {
                collect_files_recursive(sessions_dir, ".jsonl", 8, &mut seen_files);
            }
            for f in seen_files {
                let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
                let id = if store_type == "codexRollout" {
                    // rollout-<ts>-<uuid>.jsonl
                    let uuid_part = stem.rsplit('-').take(5).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("-");
                    if uuid_part.len() >= 32 { uuid_part } else { stem.to_string() }
                } else {
                    match pi_session_id_from_path(&f) {
                        Some(sid) => sid,
                        None => stem.rsplit('_').next().unwrap_or(stem).to_string(),
                    }
                };
                push(id, &mut out);
            }
        }
        "kimiWire" => {
            // JS `listEngineSessionIds` kimi sources: session_index
            // rows + lock filenames, verbatim ids. The wire-dir scan
            // stays as a third source; ids are normalized to the
            // bare form (optional `session_` stripped) across all
            // three so one session never appears in two forms.
            let normalize = |id: &str| -> String {
                id.trim()
                    .strip_prefix("session_")
                    .unwrap_or(id.trim())
                    .to_string()
            };
            if let Some(raw) = store.get("sessionsDir").and_then(Value::as_str) {
                // sessions/<wd>/<session_id>/agents/main/wire.jsonl
                let mut files: Vec<PathBuf> = Vec::new();
                for sessions_dir in expand_store_path(raw, &homes) {
                    collect_files_recursive(&sessions_dir, "wire.jsonl", 8, &mut files);
                }
                for f in files {
                    if let Some(session_dir) =
                        f.parent().and_then(|p| p.parent()).and_then(|p| p.parent())
                    {
                        let name = session_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        push(normalize(&name), &mut out);
                    }
                }
            }
            // Session index rows (`{sessionId, sessionDir, workDir}`).
            let index_raw = store
                .get("indexFile")
                .and_then(Value::as_str)
                .unwrap_or("~/.kimi-code/session_index.jsonl");
            for idx_path in expand_store_path(index_raw, &homes) {
                let Ok(text) = std::fs::read_to_string(&idx_path) else {
                    continue;
                };
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(line)
                        && let Some(sid) = v.get("sessionId").and_then(Value::as_str)
                    {
                        push(normalize(sid), &mut out);
                    }
                }
            }
            // Lock filenames (`<sessionId>.lock`).
            let mut locks_dirs: Vec<PathBuf> = Vec::new();
            if let Some(raw) = store.get("locksDir").and_then(Value::as_str) {
                locks_dirs.extend(expand_store_path(raw, &homes));
            } else {
                for h in &homes {
                    locks_dirs.push(h.join(".kimi-code").join("locks").join("sessions"));
                }
            }
            for dir in locks_dirs {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if let Some(stem) = name.strip_suffix(".lock") {
                        push(normalize(stem), &mut out);
                    }
                }
            }
        }
        "sqlite" => {
            // C1475 §1.1: opencode-class stores list from the real
            // sqlite db (first existing candidate, seat home first),
            // cwd-filtered and most-recent-first when a cwd is
            // carried, whole-table otherwise (JS parity).
            let raw_db = store
                .get("dbPath")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let db_path = expand_store_path(&raw_db, &homes)
                .into_iter()
                .find(|p| p.exists());
            if let Some(db_path) = db_path
                && let Some(conn) =
                    codinghub_engines::sqlite_ro::open_sqlite_readonly(&db_path)
                && let (Some(tbl), Some(id_col)) = (
                    store
                        .get("table")
                        .and_then(Value::as_str)
                        .and_then(sqlite_safe_ident_surgery),
                    store
                        .get("idCol")
                        .and_then(Value::as_str)
                        .and_then(sqlite_safe_ident_surgery),
                )
            {
                let cwd_col = store
                    .get("cwdCol")
                    .and_then(Value::as_str)
                    .and_then(sqlite_safe_ident_surgery);
                let time_col = store
                    .get("timeCol")
                    .and_then(Value::as_str)
                    .and_then(sqlite_safe_ident_surgery);
                let extra = store
                    .get("whereSql")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| format!(" AND ({s})"))
                    .unwrap_or_default();
                let cwd_str = ctx.cwd.as_ref().map(|p| p.to_string_lossy().to_string());
                let sql = match (&cwd_str, &cwd_col) {
                    (Some(_), Some(cwd_c)) => {
                        let order = time_col
                            .as_deref()
                            .map(|t| format!(" ORDER BY {t} DESC"))
                            .unwrap_or_default();
                        format!(
                            "SELECT {id_col} AS sid FROM {tbl} WHERE {cwd_c} = ?1{extra}{order}"
                        )
                    }
                    _ => format!("SELECT {id_col} AS sid FROM {tbl}"),
                };
                if let Ok(mut stmt) = conn.prepare(&sql) {
                    // C1490 §V.4: compare directories through
                    // safe_realpath — a symlinked cwd spelling must
                    // still match rows recorded under the real path
                    // (raw spelling kept as a legacy fallback).
                    let dir_queries: Vec<Option<String>> =
                        match (&cwd_str, &cwd_col, &ctx.cwd) {
                            (Some(_), Some(_), Some(cwd_path)) => {
                                sqlite_directory_candidates(cwd_path)
                                    .into_iter()
                                    .map(Some)
                                    .collect()
                            }
                            _ => vec![None],
                        };
                    for dir_query in &dir_queries {
                        let rows = match dir_query {
                            Some(cwd_s) => stmt.query([cwd_s.as_str()]),
                            None => stmt.query([]),
                        };
                        if let Ok(mut qrows) = rows {
                            while let Ok(Some(row)) = qrows.next() {
                                if let Ok(s) = row.get::<_, String>(0)
                                    && !s.trim().is_empty()
                                {
                                    push(s, &mut out);
                                } else if let Ok(n) = row.get::<_, i64>(0) {
                                    push(n.to_string(), &mut out);
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// C1475 §1.1-1.3: cwd fallback reverse lookup (JS
/// `lookupNativeIdByEngine` non-strict routes for the rotate
/// capture path): codex rollout first-line `cwd`, pi cwd-slug
/// directory, kimi loose lock + session index, opencode-class
/// sqlite by directory, agy summaries-db / db-head by directory.
/// Homes are seat-first via [`collect_session_homes`] — the seat's
/// own account home (explicit `ctx.home`, then proc-environ
/// `HOME`) is searched before the host home, never host-only.
/// Returns `native_id: None` with a diagnostic `how` on any miss.
pub fn lookup_native_id_by_cwd_default(
    engine: &str,
    ctx: &LookupNativeIdCtx,
    deps: &RotateDeps,
) -> NativeIdLookupOutcome {
    let miss = |how: &str| NativeIdLookupOutcome {
        native_id: None,
        how: Some(how.to_string()),
    };
    let Some(cwd) = ctx.cwd.clone() else {
        return miss("cwd 未提供，跳过目录兜底");
    };
    if cwd.as_os_str().is_empty() {
        return miss("cwd 为空，跳过目录兜底");
    }
    let cwd_s = cwd.to_string_lossy().to_string();
    let Some(spec) = get_engine_spec(engine) else {
        return miss("未知引擎，无目录兜底");
    };
    let store = spec.session_store.clone().unwrap_or(Value::Null);
    let store_type = store.get("type").and_then(Value::as_str).unwrap_or("");
    let proc_root = ctx
        .proc_root
        .clone()
        .unwrap_or_else(|| deps.proc_root_path());
    let pids = [
        ctx.pid.unwrap_or(0),
        ctx.fg_pid.unwrap_or(0),
        ctx.term_pid.unwrap_or(0),
    ];
    let homes = collect_session_homes(ctx.home.as_deref(), &pids, &proc_root, deps);
    let hit = |id: String, how: &str| NativeIdLookupOutcome {
        native_id: Some(id),
        how: Some(how.to_string()),
    };
    match store_type {
        "codexRollout" => {
            let raw = store
                .get("sessionsDir")
                .and_then(Value::as_str)
                .unwrap_or("~/.codex/sessions");
            let mut dirs = expand_store_path(raw, &homes);
            for pid in pids {
                if pid > 0
                    && let Some(ch) = deps.read_proc_env(pid, "CODEX_HOME", &proc_root)
                    && !ch.trim().is_empty()
                {
                    let d = PathBuf::from(ch.trim()).join("sessions");
                    if !dirs.contains(&d) {
                        dirs.push(d);
                    }
                }
            }
            let mut files: Vec<PathBuf> = Vec::new();
            for d in &dirs {
                collect_files_recursive(d, ".jsonl", 8, &mut files);
            }
            files.sort_by_key(|f| std::cmp::Reverse(file_mtime_ms(f)));
            for f in files.into_iter().take(40) {
                let head = read_head_text(&f, 8192);
                let Some(first) = head.lines().next() else {
                    continue;
                };
                let Ok(obj) = serde_json::from_str::<Value>(first.trim()) else {
                    continue;
                };
                let Some(meta) = obj.get("payload") else {
                    continue;
                };
                if meta.get("cwd").and_then(Value::as_str) == Some(cwd_s.as_str()) {
                    let id = meta
                        .get("id")
                        .and_then(Value::as_str)
                        .or_else(|| meta.get("session_id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(id) = id {
                        return hit(id.to_string(), "rollout cwd 精确");
                    }
                }
            }
            miss("rollout cwd 未命中")
        }
        "piSessions" => {
            let raw = store
                .get("sessionsDir")
                .and_then(Value::as_str)
                .unwrap_or("~/.pi/agent/sessions");
            let mut dirs: Vec<PathBuf> = Vec::new();
            for pid in pids {
                if pid > 0 {
                    if let Some(sd) = deps.read_proc_env(
                        pid,
                        "PI_CODING_AGENT_SESSION_DIR",
                        &proc_root,
                    ) && !sd.trim().is_empty()
                    {
                        dirs.extend(expand_store_path(sd.trim(), &homes));
                    }
                    if let Some(pd) =
                        deps.read_proc_env(pid, "PI_CODING_AGENT_DIR", &proc_root)
                        && !pd.trim().is_empty()
                    {
                        let cand = format!("{}/sessions", pd.trim().trim_end_matches('/'));
                        dirs.extend(expand_store_path(&cand, &homes));
                    }
                }
            }
            if let Some(sd) = deps.env.get("PI_CODING_AGENT_SESSION_DIR") {
                let sd = sd.trim();
                if !sd.is_empty() {
                    dirs.extend(expand_store_path(sd, &homes));
                }
            }
            dirs.extend(expand_store_path(raw, &homes));
            let slug = pi_cwd_slug(&cwd);
            for base in dirs {
                let slug_dir = base.join(&slug);
                let Ok(entries) = std::fs::read_dir(&slug_dir) else {
                    continue;
                };
                let mut files: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension().is_some_and(|x| x == "jsonl") && p.is_file()
                    })
                    .collect();
                files.sort_by_key(|f| std::cmp::Reverse(file_mtime_ms(f)));
                for f in files.into_iter().take(10) {
                    if let Some(sid) = pi_session_id_from_path(&f) {
                        return hit(sid, "pi sessions cwd slug 精确");
                    }
                }
            }
            miss("pi sessions 未命中")
        }
        "kimiWire" => {
            // 1) Loose lock files: JSON lock with a session id,
            // cwd-filtered when the lock carries a work dir.
            let mut locks_dirs: Vec<PathBuf> = Vec::new();
            for pid in pids {
                if pid > 0
                    && let Some(iso) =
                        deps.read_proc_env(pid, "KIMI_CODE_HOME", &proc_root)
                    && !iso.trim().is_empty()
                {
                    let cand = format!("{}/locks/sessions", iso.trim().trim_end_matches('/'));
                    locks_dirs.extend(expand_store_path(&cand, &homes));
                }
            }
            if let Some(raw) = store.get("locksDir").and_then(Value::as_str) {
                locks_dirs.extend(expand_store_path(raw, &homes));
            } else {
                for h in &homes {
                    locks_dirs.push(h.join(".kimi-code").join("locks").join("sessions"));
                }
            }
            let mut lock_hits: Vec<(String, i64)> = Vec::new();
            for dir in locks_dirs {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    let head = read_head_text(&path, 4096);
                    let Ok(json) = serde_json::from_str::<Value>(&head) else {
                        continue;
                    };
                    let sid = json
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .or_else(|| json.get("session_id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let wd = json
                        .get("workDir")
                        .and_then(Value::as_str)
                        .or_else(|| json.get("cwd").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if sid.is_none() && wd.is_none() {
                        continue;
                    }
                    if let Some(wd) = wd
                        && wd != cwd_s.as_str()
                    {
                        continue;
                    }
                    if let Some(sid) = sid {
                        lock_hits.push((sid, file_mtime_ms(&path)));
                    }
                }
            }
            lock_hits.sort_by(|a, b| b.1.cmp(&a.1));
            if let Some((sid, _)) = lock_hits.into_iter().next() {
                return hit(sid, "kimi 锁文件");
            }
            // 2) Session index by workDir, newest state.json first.
            let index_raw = store
                .get("indexFile")
                .and_then(Value::as_str)
                .unwrap_or("~/.kimi-code/session_index.jsonl");
            let mut index_hits: Vec<(String, i64)> = Vec::new();
            for idx_path in expand_store_path(index_raw, &homes) {
                let Ok(text) = std::fs::read_to_string(&idx_path) else {
                    continue;
                };
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if v.get("workDir").and_then(Value::as_str) != Some(cwd_s.as_str()) {
                        continue;
                    }
                    let (Some(sid), Some(sdir)) = (
                        v.get("sessionId").and_then(Value::as_str),
                        v.get("sessionDir").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    let mtime = file_mtime_ms(&PathBuf::from(sdir).join("state.json"));
                    if mtime > 0 {
                        index_hits.push((sid.to_string(), mtime));
                    }
                }
            }
            index_hits.sort_by(|a, b| b.1.cmp(&a.1));
            if let Some((sid, _)) = index_hits.into_iter().next() {
                return hit(sid, "index cwd 降序兜底");
            }
            miss("kimi 会话未命中")
        }
        "sqlite" => {
            let raw_db = store
                .get("dbPath")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let db_path = expand_store_path(&raw_db, &homes)
                .into_iter()
                .find(|p| p.exists());
            let Some(db_path) = db_path else {
                return miss("sqlite 文件不存在");
            };
            let Some(conn) =
                codinghub_engines::sqlite_ro::open_sqlite_readonly(&db_path)
            else {
                return miss("sqlite 文件不存在");
            };
            let (Some(tbl), Some(id_col), Some(cwd_col)) = (
                store
                    .get("table")
                    .and_then(Value::as_str)
                    .and_then(sqlite_safe_ident_surgery),
                store
                    .get("idCol")
                    .and_then(Value::as_str)
                    .and_then(sqlite_safe_ident_surgery),
                store
                    .get("cwdCol")
                    .and_then(Value::as_str)
                    .and_then(sqlite_safe_ident_surgery),
            ) else {
                return miss("sqlite 未命中");
            };
            let time_col = store
                .get("timeCol")
                .and_then(Value::as_str)
                .and_then(sqlite_safe_ident_surgery);
            let extra = store
                .get("whereSql")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(" AND ({s})"))
                .unwrap_or_default();
            let order = time_col
                .as_deref()
                .map(|t| format!(" ORDER BY {t} DESC"))
                .unwrap_or_default();
            let sql = format!(
                "SELECT {id_col} AS sid FROM {tbl} WHERE {cwd_col} = ?1{extra}{order} LIMIT 1"
            );
            // C1490 §V.4: realpath-first directory spellings.
            for dir_candidate in sqlite_directory_candidates(&cwd) {
                if let Ok(mut stmt) = conn.prepare(&sql)
                    && let Ok(mut rows) = stmt.query([dir_candidate.as_str()])
                    && let Ok(Some(row)) = rows.next()
                    && let Ok(sid) = row.get::<_, String>(0)
                    && !sid.trim().is_empty()
                {
                    return hit(sid, "sqlite cwd 最近匹配");
                }
            }
            miss("sqlite 未命中")
        }
        "agyDb" => {
            // Summaries db by cwd first (exact directory match).
            let summaries_raw = store
                .get("summariesDb")
                .and_then(Value::as_str)
                .unwrap_or("~/.gemini/antigravity-cli/conversation_summaries.db");
            if let Some(db_path) = expand_store_path(summaries_raw, &homes)
                .into_iter()
                .find(|p| p.exists())
                && let Some(conn) =
                    codinghub_engines::sqlite_ro::open_sqlite_readonly(&db_path)
            {
                let tables: Vec<String> = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                    .ok()
                    .map(|mut stmt| {
                        let mut names = Vec::new();
                        if let Ok(mut rows) = stmt.query([]) {
                            while let Ok(Some(row)) = rows.next() {
                                if let Ok(n) = row.get::<_, String>(0) {
                                    names.push(n);
                                }
                            }
                        }
                        names
                    })
                    .unwrap_or_default();
                for tbl_name in tables {
                    let Some(tbl) = sqlite_safe_ident_surgery(&tbl_name) else {
                        continue;
                    };
                    let pragma_sql = format!("PRAGMA table_info({tbl})");
                    let cols: Vec<String> = conn
                        .prepare(&pragma_sql)
                        .ok()
                        .map(|mut stmt| {
                            let mut names = Vec::new();
                            if let Ok(mut rows) = stmt.query([]) {
                                while let Ok(Some(row)) = rows.next() {
                                    if let Ok(n) = row.get::<_, String>(1) {
                                        names.push(n);
                                    }
                                }
                            }
                            names
                        })
                        .unwrap_or_default();
                    let pick = |candidates: &[&str]| -> Option<String> {
                        cols.iter()
                            .find(|c| {
                                let lc = c.to_lowercase();
                                candidates.contains(&lc.as_str())
                            })
                            .and_then(|c| sqlite_safe_ident_surgery(c))
                    };
                    let (Some(id_col), Some(cwd_col)) = (
                        pick(&["id", "conversation_id", "session_id"]),
                        pick(&[
                            "cwd",
                            "workspace",
                            "workspace_path",
                            "directory",
                            "project_dir",
                            "working_dir",
                        ]),
                    ) else {
                        continue;
                    };
                    let order = pick(&[
                        "updated_at",
                        "last_updated",
                        "mtime",
                        "modified_at",
                        "timestamp",
                        "created_at",
                    ])
                    .map(|t| format!(" ORDER BY {t} DESC"))
                    .unwrap_or_default();
                    let sql = format!(
                        "SELECT {id_col} AS sid FROM {tbl} WHERE {cwd_col} = ?1{order} LIMIT 1"
                    );
                    if let Ok(mut stmt) = conn.prepare(&sql)
                        && let Ok(mut rows) = stmt.query([cwd_s.as_str()])
                        && let Ok(Some(row)) = rows.next()
                        && let Ok(sid) = row.get::<_, String>(0)
                        && !sid.trim().is_empty()
                    {
                        return hit(sid, "summaries.db cwd 精确");
                    }
                }
            }
            // Head scan: newest few conversation db files whose
            // head bytes contain the cwd string.
            let raw_conv = store
                .get("conversationsDir")
                .and_then(Value::as_str)
                .unwrap_or("~/.gemini/antigravity-cli/conversations");
            if let Some(head_dir) = expand_store_path(raw_conv, &homes)
                .into_iter()
                .find(|p| p.exists())
                && let Ok(entries) = std::fs::read_dir(&head_dir)
            {
                let mut dbs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension().is_some_and(|x| x == "db") && p.is_file()
                    })
                    .collect();
                dbs.sort_by_key(|f| std::cmp::Reverse(file_mtime_ms(f)));
                for db in dbs.into_iter().take(5) {
                    let head = read_head_text(&db, 65_536);
                    if head.contains(&cwd_s)
                        && let Some(stem) = db
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .filter(|s| !s.is_empty())
                    {
                        return hit(stem, "db 头部含 cwd（轻量启发式）");
                    }
                }
            }
            miss("agy db 未命中")
        }
        _ => miss("无目录兜底"),
    }
}

// ---------------------------------------------------------------------------
// CLI-upgrade detection (rotate.mjs:2726-2784)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn read_proc_start_ms(proc_root: &Path, pid: i64, clk_tck: f64) -> Option<f64> {
    let stat_text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let idx = stat_text.rfind(')')?;
    let rest: Vec<&str> = stat_text[idx + 1..].split_whitespace().collect();
    let start_ticks: f64 = rest.get(19)?.parse::<f64>().ok()?;
    let pid_dir_mtime = || {
        std::fs::metadata(proc_root.join(pid.to_string()))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as f64)
    };
    let btime: Option<f64> = std::fs::read_to_string(proc_root.join("stat"))
        .ok()
        .and_then(|text| {
            text.lines().find_map(|l| {
                l.strip_prefix("btime ").and_then(|v| v.trim().parse::<f64>().ok())
            })
        });
    match btime {
        Some(btime) => {
            let tck = if clk_tck > 0.0 { clk_tck } else { 100.0 };
            Some(btime * 1000.0 + (start_ticks * 1000.0) / tck)
        }
        None => pid_dir_mtime(),
    }
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeProbeInputs {
    /// Foreground argv line.
    pub fg_argv: String,
    /// Foreground pid.
    pub fg_pid: Option<i64>,
    /// Transcript jsonl path.
    pub jsonl_path: Option<PathBuf>,
    /// Session id.
    pub session_id: Option<String>,
    /// Project/working dir for read-only seat-runtime cache lookup.
    pub cwd: Option<PathBuf>,
    /// Home override.
    pub home: Option<PathBuf>,
    /// Config dir override.
    pub config_dir: Option<PathBuf>,
    /// Screen text.
    pub screen_text: Option<String>,
    /// Read settings files.
    pub read_settings: bool,
    /// Explicit model.
    pub explicit_model: Option<String>,
    /// Explicit effort.
    pub explicit_effort: Option<String>,
}

fn runtime_probe(inputs: &RuntimeProbeInputs, deps: &RotateDeps) -> codinghub_engines::ResumeRuntimeProbe {
    codinghub_engines::ResumeRuntimeProbe {
        fg_pid: inputs.fg_pid.and_then(|p| u32::try_from(p).ok()),
        term_pid: None,
        fg_argv: codinghub_engines::tokenize_argv(&inputs.fg_argv),
        fg_argv_text: Some(inputs.fg_argv.clone()),
        screen_text: inputs.screen_text.clone(),
        config_dir: inputs.config_dir.clone(),
        home: inputs.home.clone(),
        proc_root: Some(deps.proc_root_path()),
        env: deps.runtime_env_override.clone(),
        session_id: inputs.session_id.clone(),
        cwd: inputs.cwd.clone(),
        jsonl_path: inputs.jsonl_path.clone(),
        explicit_model: inputs.explicit_model.clone(),
        explicit_effort: inputs.explicit_effort.clone(),
        opencode_db_path: None,
        read_settings: inputs.read_settings,
        engines_json_override: None,
        data_dir: None,
    }
}

/// Extract `{model, effort}` for an engine (engines crate).
pub fn extract_session_runtime(
    engine: &str,
    inputs: &RuntimeProbeInputs,
    deps: &RotateDeps,
) -> (Option<String>, Option<String>) {
    let probe = runtime_probe(inputs, deps);
    let cfg = codinghub_engines::extract_session_runtime_config(engine, &probe);
    (cfg.model, cfg.effort)
}

#[allow(dead_code)]
fn coerce_verified_runtime(
    value: (Option<String>, Option<String>),
    engine: &str,
) -> (Option<String>, Option<String>) {
    let (model, effort) = value;
    let model = model.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let effort = codinghub_engines::validate_engine_effort(engine, effort.as_deref());
    (model, effort)
}

// ---------------------------------------------------------------------------
// Registry sync default (rotate.mjs:3012-3063)
// ---------------------------------------------------------------------------

/// JS `defaultSyncProjectRegistry(root, patch)` (internal,
/// rotate.mjs:3012): only refresh already-registered projects.
/// Returns the JS-shaped result object as JSON.
// ---------------------------------------------------------------------------
// Active-surgery state + failed-surgery finalization (rotate.mjs:282-283, 904-977)
// ---------------------------------------------------------------------------

/// Process-wide active surgery marker (JS `activeSurgeryState`).
#[derive(Clone)]
pub struct ActiveSurgeryState {
    /// Project root (lossy string form, JS identity compare).
    pub root: String,
    /// Role.
    pub role: String,
    /// Lock path.
    pub lock_path: Option<PathBuf>,
    /// Terminal.
    pub hc_term: Option<String>,
    /// Whether the old session has been mutated.
    pub session_mutated: bool,
    /// Release-keeps callback.
    pub release_keeps: Option<ReleaseKeepFn>,
    /// Whether this surgery enabled the pane `keep` (C1490 §II.3):
    /// shared with the worker signal controller when present, so
    /// abort finalization releases keep only when this surgery
    /// turned it on — never a seat's pre-existing keep setting.
    pub keep_enabled_by_surgery: Arc<AtomicBool>,
}

static ACTIVE_SURGERY_STATE: Mutex<Option<ActiveSurgeryState>> = Mutex::new(None);

fn set_active_surgery_state(state: ActiveSurgeryState) {
    if let Ok(mut guard) = ACTIVE_SURGERY_STATE.lock() {
        *guard = Some(state);
    }
}

pub(crate) fn clear_active_surgery_state(root: &str, role: &str) {
    if let Ok(mut guard) = ACTIVE_SURGERY_STATE.lock() {
        let matches = guard
            .as_ref()
            .is_some_and(|s| s.root == root && s.role == role);
        if matches {
            *guard = None;
        }
    }
}

pub(super) fn mark_active_session_mutated(root: &str, role: &str, release_keeps: Option<ReleaseKeepFn>) {
    if let Ok(mut guard) = ACTIVE_SURGERY_STATE.lock()
        && let Some(state) = guard.as_mut()
            && state.root == root && state.role == role {
                state.session_mutated = true;
                if release_keeps.is_some() {
                    state.release_keeps = release_keeps;
                }
            }
}

/// Snapshot of the active surgery marker (for CLI abort handling /
/// tests).
pub fn active_surgery_state() -> Option<ActiveSurgeryState> {
    ACTIVE_SURGERY_STATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.clone()))
}

/// Finalize-failed-surgery parameters (JS opts object).
#[derive(Clone, Default)]
pub struct FinalizeFailedParams {
    /// Project root.
    pub root: Option<PathBuf>,
    /// Role.
    pub role: String,
    /// Explicit lock path (overrides root/role derivation).
    pub lock_path: Option<PathBuf>,
    /// Terminal for lifecycle label.
    pub hc_term: Option<String>,
    /// Failure reason (truncated to 400 chars like JS).
    pub reason: String,
    /// Whether the old session was already mutated.
    pub session_mutated: bool,
    /// Release-keeps callback.
    pub release_keeps: Option<ReleaseKeepFn>,
    /// Clock override ms.
    pub now_ms: Option<i64>,
    /// Extra result fields (JS `extra` spread).
    pub extra: Option<Value>,
}

/// Finalize-failed outcome (JS `{ok:false, exitCode:7, blocked?|preStopFail?, reason}`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FinalizeFailedOutcome {
    /// Always false.
    pub ok: bool,
    /// Exit code (always 7).
    pub exit_code: i64,
    /// Blocked marker (sessionMutated failures).
    pub blocked: Option<bool>,
    /// Pre-stop marker (untouched-session failures).
    pub pre_stop_fail: Option<bool>,
    /// Truncated reason.
    pub reason: String,
    /// Extra passthrough fields.
    pub extra: Value,
}

/// JS `finalizeFailedSurgery({...})` (rotate.mjs:904): the unified
/// failure landing pad. Never signals a process; never deletes
/// handoff documents. Untouched-session failures delete the lock +
/// clear the label; mutated failures atomically write
/// `blocked:true` + `rotating_blocked`.
pub fn finalize_failed_surgery(
    params: &FinalizeFailedParams,
    deps: &RotateDeps,
    on_log: Option<&LogFn>,
) -> FinalizeFailedOutcome {
    let reason_text: String = {
        let r = if params.reason.is_empty() {
            "surgery_failed".to_string()
        } else {
            params.reason.clone()
        };
        r.chars().take(400).collect()
    };
    let now_ms = params
        .now_ms
        .filter(|v| *v != 0)
        .unwrap_or_else(|| deps.now_ms());
    // C1490 §II.2 + C1501 §II.2: every finalize path (ordinary
    // error or signal abort) takes the controller's single
    // finalization claim first, strictly exclusive: proceed only
    // when this thread owns the claim (won it here, or won it
    // earlier on this same thread in a claim-then-finalize
    // chain). A claim held by the signal thread or another path
    // (`claim_finalize` for us returns false) stands down
    // immediately — never a second finalization pass.
    if let Some(controller) = &deps.worker_signal
        && !controller.claim_finalize_or_owned_by_current_thread()
    {
        return FinalizeFailedOutcome {
            ok: false,
            exit_code: 7,
            blocked: if params.session_mutated { Some(true) } else { None },
            pre_stop_fail: if params.session_mutated { None } else { Some(true) },
            reason: reason_text,
            extra: params.extra.clone().unwrap_or(Value::Null),
        };
    }
    if let Some(release) = &params.release_keeps {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| release()));
    }
    let root_str = params
        .root
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut file: Option<PathBuf> = params
        .lock_path
        .clone()
        .filter(|p| !p.as_os_str().is_empty());
    if file.is_none()
        && let Some(root) = &params.root
            && !params.role.is_empty()
                && let Ok(dir) = handoff::get_handoff_dir(root, &params.role) {
                    file = Some(dir.join(ROTATE_LOCK_FILENAME));
                }
    if params.session_mutated {
        if let Some(file_path) = &file {
            let prev = read_prev_lock_object(file_path);
            let mut next = prev.clone();
            if let Some(obj) = next.as_object_mut() {
                let phase_ok = obj
                    .get("phase")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.is_empty());
                if !phase_ok {
                    obj.insert("phase".to_string(), Value::String("switching".to_string()));
                }
                obj.insert("pid".to_string(), Value::from(std::process::id() as i64));
                obj.insert("blocked".to_string(), Value::Bool(true));
                obj.insert("blockedAt".to_string(), Value::from(now_ms));
                obj.insert("blockedReason".to_string(), Value::String(reason_text.clone()));
                obj.insert("heartbeatAt".to_string(), Value::from(now_ms));
            }
            if let Ok(json) = serde_json::to_string_pretty(&next) {
                let _ = lock::atomic_write_text(file_path, &format!("{json}\n"));
            }
        }
        if let Some(term) = params.hc_term.as_deref().filter(|s| !s.is_empty()) {
            let _ = lock::set_hc_lifecycle_deps(deps, term, Some("rotating_blocked"));
        }
        if let Some(root) = &params.root
            && !params.role.is_empty() {
                let detail = serde_json::json!({
                    "sessionMutated": true,
                    "blocked": true,
                    "blockedAt": now_ms,
                    "blockedReason": reason_text,
                })
                .to_string();
                let _ = lock::append_rotate_log(root, &params.role, "surgery_failed_blocked", &detail);
            }
        if let Some(log) = on_log {
            log(
                "手术失败转阻塞",
                &format!("blocked:true blockedAt={now_ms} reason={reason_text}"),
            );
        }
    } else {
        if let Some(file_path) = &file {
            if params.lock_path.is_none() {
                if let Some(root) = &params.root {
                    let _ = lock::delete_rotate_lock(root, &params.role);
                }
            } else {
                let _ = std::fs::remove_file(file_path);
            }
        }
        if let Some(term) = params.hc_term.as_deref().filter(|s| !s.is_empty()) {
            let _ = lock::set_hc_lifecycle_deps(deps, term, Some(""));
        }
        if let Some(root) = &params.root
            && !params.role.is_empty() {
                let detail = serde_json::json!({
                    "sessionMutated": false,
                    "blocked": false,
                    "reason": reason_text,
                })
                .to_string();
                let _ = lock::append_rotate_log(root, &params.role, "surgery_failed_cleared", &detail);
            }
        if let Some(log) = on_log {
            log("停旧前失败已清锁", &reason_text);
        }
    }
    clear_active_surgery_state(&root_str, &params.role);
    FinalizeFailedOutcome {
        ok: false,
        exit_code: 7,
        blocked: if params.session_mutated { Some(true) } else { None },
        pre_stop_fail: if params.session_mutated { None } else { Some(true) },
        reason: reason_text,
        extra: params.extra.clone().unwrap_or(Value::Null),
    }
}

fn read_prev_lock_object(file: &Path) -> Value {
    match std::fs::read_to_string(file)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        Some(v) if v.is_object() => v,
        _ => Value::Object(Map::new()),
    }
}

// ---------------------------------------------------------------------------
// Wait for engine foreground (rotate.mjs:2562-2631)
// ---------------------------------------------------------------------------

/// Wait-foreground outcome (JS `{ok, stage?, reason?}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaitForegroundOutcome {
    /// Whether the engine reached the foreground ready.
    pub ok: bool,
    /// Failure stage (`fg_not_started` / `status_not_ready`).
    pub stage: Option<String>,
    /// Failure reason.
    pub reason: Option<String>,
}

/// JS `waitEngineForeground(deps, term, engine)` (internal,
/// rotate.mjs:2562).
pub fn wait_engine_foreground(deps: &RotateDeps, term: &str, engine: &str) -> WaitForegroundOutcome {
    let spec = get_engine_spec(engine);
    let deadline = deps.now_ms() + deps.engine_wait_ms();
    loop {
        let g = deps.hc_get_obs(term);
        if is_target_engine_running(&g, spec) {
            break;
        }
        if deps.now_ms() >= deadline {
            if !is_confirmed_idle_shell(&g) {
                let slice: String = g.fg_argv.chars().take(40).collect();
                return WaitForegroundOutcome {
                    ok: false,
                    stage: Some("status_not_ready".to_string()),
                    reason: Some(format!(
                        "新引擎前台被非 shell 进程占据或 status 未就绪（{slice}）"
                    )),
                };
            }
            let slice: String = g.fg_argv.chars().take(40).collect();
            return WaitForegroundOutcome {
                ok: false,
                stage: Some("fg_not_started".to_string()),
                reason: Some(format!("新引擎前台未就绪（{slice}）")),
            };
        }
        if !deps.sleep_interruptible_ms(deps.poll_ms()) {
            return WaitForegroundOutcome {
                ok: false,
                stage: Some("interrupted_by_signal".to_string()),
                reason: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
            };
        }
    }
    if let Some(spec) = spec {
        if spec.kind.as_deref() == Some("herdrNative") {
            let poll_interval = deps.poll_ms().max(1);
            let max_polls = ((deps.engine_wait_ms() as f64) / (poll_interval as f64)).ceil().max(1.0) as i64;
            let explicit_null_wait = deps.env.contains_key("ROTATE_NULL_STATUS_WAIT_MS");
            let null_poll_cap = if !explicit_null_wait && deps.poll_ms() <= 50 {
                2
            } else {
                ((deps.null_status_wait_ms() as f64) / (poll_interval as f64))
                    .ceil()
                    .max(1.0) as i64
            };
            let mut polls: i64 = 0;
            let mut null_polls: i64 = 0;
            loop {
                let g = deps.hc_get_obs(term);
                polls += 1;
                let status = g
                    .status_state()
                    .map(|s| s.trim().to_lowercase())
                    .unwrap_or_default();
                if status == "idle" || status == "done" {
                    if !deps.sleep_interruptible_ms(deps.ready_settle_ms()) {
                        return WaitForegroundOutcome {
                            ok: false,
                            stage: Some("interrupted_by_signal".to_string()),
                            reason: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
                        };
                    }
                    return WaitForegroundOutcome {
                        ok: true,
                        ..Default::default()
                    };
                }
                if status.is_empty() {
                    null_polls += 1;
                    if null_polls >= null_poll_cap {
                        return WaitForegroundOutcome {
                            ok: true,
                            ..Default::default()
                        };
                    }
                }
                if polls >= max_polls || deps.now_ms() >= deadline {
                    return WaitForegroundOutcome {
                        ok: false,
                        stage: Some("status_not_ready".to_string()),
                        reason: Some(format!(
                            "新引擎 status 未就绪（{}）",
                            if status.is_empty() { "null" } else { &status }
                        )),
                    };
                }
                if !deps.sleep_interruptible_ms(deps.poll_ms()) {
            return WaitForegroundOutcome {
                ok: false,
                stage: Some("interrupted_by_signal".to_string()),
                reason: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
            };
        }
            }
        }
        if !spec.screen_idle.is_empty() {
            let tail_lines = if spec.screen_tail_lines > 0 {
                spec.screen_tail_lines as usize
            } else {
                35
            };
            loop {
                let Some(read_fn) = &deps.hc_read else {
                    break;
                };
                let raw = read_fn(term);
                let stripped = strip_ansi(&raw);
                let lines: Vec<&str> = stripped.lines().collect();
                let start = lines.len().saturating_sub(tail_lines);
                let tail = lines[start..].join("\n");
                let mut matched = false;
                for pattern in &spec.screen_idle {
                    if let Ok(re) = regex::Regex::new(&format!("(?i){pattern}"))
                        && re.is_match(&tail) {
                            matched = true;
                            break;
                        }
                }
                if matched {
                    break;
                }
                if deps.now_ms() >= deadline {
                    break;
                }
                if !deps.sleep_interruptible_ms(deps.poll_ms()) {
            return WaitForegroundOutcome {
                ok: false,
                stage: Some("interrupted_by_signal".to_string()),
                reason: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
            };
        }
            }
        }
    }
    WaitForegroundOutcome {
        ok: true,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Seat-env sync after rotate (rotate.mjs:4257-4300)
// ---------------------------------------------------------------------------

/// Sync-seat-env parameters (JS opts object).
#[derive(Debug, Clone, Default)]
pub struct SyncSeatEnvAfterRotateParams {
    /// Project root.
    pub root: PathBuf,
    /// Role.
    pub role: String,
    /// Engine (launch engine).
    pub engine: String,
    /// New native id.
    pub new_native_id: String,
    /// Terminal.
    pub term: String,
    /// Cross-engine flag.
    pub cross_engine: bool,
}

/// Sync-seat-env outcome (JS upsert/skipped result subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncSeatEnvOutcome {
    /// Whether the sync succeeded.
    pub ok: bool,
    /// Whether anything changed.
    pub changed: bool,
    /// Row count.
    pub count: usize,
    /// Whether the sync was skipped.
    pub skipped: bool,
    /// Skip/failure reason.
    pub reason: Option<String>,
    /// Error text.
    pub error: Option<String>,
}

fn skipped_sync(reason: &str) -> SyncSeatEnvOutcome {
    SyncSeatEnvOutcome {
        ok: false,
        changed: false,
        count: 0,
        skipped: true,
        reason: Some(reason.to_string()),
        error: None,
    }
}

/// JS `syncSeatEnvAfterRotate({...})` (rotate.mjs:4257).
pub fn sync_seat_env_after_rotate(
    params: &SyncSeatEnvAfterRotateParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> SyncSeatEnvOutcome {
    let result = sync_seat_env_after_rotate_inner(params, deps, on_log);
    match result {
        Ok(outcome) => outcome,
        Err(e) => {
            on_log(
                &format!("{} 席位环境刷新失败", params.role),
                &e.chars().take(160).collect::<String>(),
            );
            SyncSeatEnvOutcome {
                ok: false,
                changed: false,
                count: 0,
                skipped: false,
                reason: None,
                error: Some(e),
            }
        }
    }
}

fn sync_seat_env_after_rotate_inner(
    params: &SyncSeatEnvAfterRotateParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<SyncSeatEnvOutcome, String> {
    if params.root.as_os_str().is_empty()
        || params.role.is_empty()
        || params.engine.is_empty()
        || params.new_native_id.is_empty()
    {
        return Ok(skipped_sync("missing_args"));
    }
    if deps.seat_env_sync == Some(false) {
        return Ok(skipped_sync("disabled"));
    }
    let forced = deps.seat_env_sync == Some(true);
    if !forced
        && (deps.hc_bin_present()
            || codinghub_project::test_guard::is_test_mode(Some(&deps.env)))
    {
        return Ok(skipped_sync("test_mode"));
    }
    let home_dir = deps.home_dir_path();
    let proc_root = deps
        .proc_root
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            deps.env
                .get("WATCHDOG_PROC_ROOT")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let info: Option<crate::watchdog::TerminalObservation> = if params.term.is_empty() {
        None
    } else if deps.hc_get.is_some() {
        Some(deps.hc_get_obs(&params.term).to_terminal_observation())
    } else {
        None
    };
    let member = codinghub_project::roster::RosterMember::new(
        &params.role,
        &params.role,
        &params.engine,
        "",
        &params.new_native_id,
        "—",
        "—",
        "local",
        "在岗",
        "",
    );
    let probe_opts = crate::seat_env::ProbeOptions {
        home_dir: Some(home_dir.clone()),
        proc_root: Some(proc_root),
        read_proc_env_var: deps.read_proc_env_var.clone(),
    };
    let probed = info.as_ref().and_then(|obs| {
        crate::seat_env::probe_live_seat_env(&member, obs, &probe_opts, &deps.env)
    });
    let find_prev = || {
        crate::seat_env::find_persisted_seat_env(
            &crate::seat_env::PersistedSeatEnvSource::Root(params.root.clone()),
            Some(&params.role),
            Some(&params.engine),
            None,
            &home_dir,
            &deps.env,
        )
    };
    let entry = match probed {
        Some(mut e) => {
            if !params.cross_engine && e.account_home.is_none() && e.instance_dir.is_none()
                && let Some(prev) = find_prev() {
                    e.account_home = prev.account_home;
                    e.instance_dir = prev.instance_dir;
                }
            codinghub_project::roster::SeatEnv {
                name: params.role.clone(),
                engine: params.engine.clone(),
                native_id: params.new_native_id.clone(),
                account_home: e.account_home,
                instance_dir: e.instance_dir,
            }
        }
        None => {
            if let Some(prev) = find_prev() {
                codinghub_project::roster::SeatEnv {
                    name: params.role.clone(),
                    engine: params.engine.clone(),
                    native_id: params.new_native_id.clone(),
                    account_home: prev.account_home,
                    instance_dir: prev.instance_dir,
                }
            } else {
                codinghub_project::roster::SeatEnv {
                    name: params.role.clone(),
                    engine: params.engine.clone(),
                    native_id: params.new_native_id.clone(),
                    account_home: None,
                    instance_dir: None,
                }
            }
        }
    };
    let res = codinghub_project::roster::upsert_roster_seat_env_with_env(
        &params.root,
        &[entry],
        &codinghub_project::roster::UpsertSeatEnvOptions {
            home_dir: Some(home_dir),
        },
        &deps.env,
    )
    .map_err(|e| e.to_string())?;
    if res.changed {
        on_log(
            &format!("{} 席位环境回写", params.role),
            &format!("{} 条（{}）", res.count, params.engine),
        );
    }
    Ok(SyncSeatEnvOutcome {
        ok: res.ok,
        changed: res.changed,
        count: res.count,
        skipped: false,
        reason: None,
        error: res.error,
    })
}

// ---------------------------------------------------------------------------
// Finalize captured session (rotate.mjs:4311-4406)
// ---------------------------------------------------------------------------

/// Finalize-captured parameters (JS opts object).
#[derive(Clone, Default)]
pub struct FinalizeCapturedParams {
    /// Project root.
    pub root: PathBuf,
    /// Role.
    pub role: String,
    /// Terminal.
    pub term: String,
    /// Original engine.
    pub engine: String,
    /// Launch engine.
    pub launch_engine: String,
    /// Cross-engine flag.
    pub cross_engine: bool,
    /// Explicit agent choice flag.
    pub explicit_agent_choice: bool,
    /// Isolated instance script.
    pub iso1: Option<InstanceScript>,
    /// Extra model/effort args.
    pub extra_args: Vec<String>,
    /// Handoff dir.
    pub handoff_dir: PathBuf,
    /// Old id8.
    pub old_id8: String,
    /// New native id.
    pub new_id: String,
    /// Disable-native flag.
    pub disable_native: bool,
    /// Resolved profile.
    pub profile_resolved: Option<ResolvedProfile>,
    /// Profile id text.
    pub profile_id: Option<String>,
}

/// Finalize-captured outcome (JS `{ok:true, exitCode:0, newNativeId}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinalizeCapturedOutcome {
    /// Whether every post-capture writeback landed (C1448 §3.3).
    pub ok: bool,
    /// Exit code (0 on success, 7 on blocked finalize failure).
    pub exit_code: i64,
    /// Failure reason when `ok` is false.
    pub reason: Option<String>,
    /// New native id.
    pub new_native_id: Option<String>,
}

/// JS `resolveAgyActualHome(term, deps)` (internal, rotate.mjs:4239).
pub fn resolve_agy_actual_home(term: &str, deps: &RotateDeps) -> PathBuf {
    let g = deps.hc_get_obs(term);
    if !g.error
        && let Some(fg_pid) = g.fg_pid
            && let Some(home) = deps.read_proc_env(fg_pid, "HOME", &deps.proc_root_path())
                && !home.is_empty() {
                    return PathBuf::from(home);
                }
    read_agy_default_home(&ReadAgyDefaultHomeParams {
        data_dir: None,
        host_home: None,
        env: deps.env.clone(),
    })
    .unwrap_or_else(|| deps.host_home_path())
}

/// JS `finalizeCapturedSession({...})` (rotate.mjs:4311): roster
/// writeback -> isolated-script writeback -> hc labels -> seat-env
/// sync -> LATEST patch -> awaiting_new lock -> delete pending
/// (only here, never before capture).
pub fn finalize_captured_session(
    params: &FinalizeCapturedParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> FinalizeCapturedOutcome {
    // C1448 §3.3: every post-capture writeback failure lands here —
    // the pending handoff is retained, the lock is marked
    // blocked:true / rotating_blocked, and no success is reported.
    let blocked_fail = |reason: String| -> FinalizeCapturedOutcome {
        let now = deps.now_ms();
        let mut patch = Map::new();
        // Keep the lock readable (pid+phase) even when no prior
        // lock existed to merge over.
        patch.insert("pid".to_string(), Value::from(std::process::id() as i64));
        let prev_phase = lock::read_rotate_lock_raw(&params.root, &params.role)
            .and_then(|l| {
                l.get("phase")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "switching".to_string());
        patch.insert("phase".to_string(), Value::String(prev_phase));
        patch.insert("blocked".to_string(), Value::Bool(true));
        patch.insert("blockedAt".to_string(), Value::from(now));
        patch.insert("blockedReason".to_string(), Value::String(reason.clone()));
        patch.insert("heartbeatAt".to_string(), Value::from(now));
        patch.insert("newNativeId".to_string(), Value::String(params.new_id.clone()));
        let _ = lock::write_rotate_lock(&params.root, &params.role, &Value::Object(patch));
        let _ = lock::set_hc_lifecycle_deps(deps, &params.term, Some("rotating_blocked"));
        let detail = serde_json::json!({
            "sessionMutated": true,
            "blocked": true,
            "blockedAt": now,
            "blockedReason": reason,
        })
        .to_string();
        let _ = lock::append_rotate_log(&params.root, &params.role, "finalize_failed_blocked", &detail);
        on_log("收尾失败转阻塞（保留交接稿）", &reason);
        clear_active_surgery_state(&params.root.to_string_lossy(), &params.role);
        FinalizeCapturedOutcome {
            ok: false,
            exit_code: 7,
            reason: Some(reason),
            new_native_id: Some(params.new_id.clone()),
        }
    };
    let roster_ok = if params.cross_engine {
        update_roster_engine_and_native_id(
            &params.root,
            &params.role,
            &params.launch_engine,
            &params.new_id,
            on_log,
        )
    } else {
        update_roster_native_id(&params.root, &params.role, &params.new_id, on_log)
    };
    if !roster_ok {
        return blocked_fail("roster_new_native_id_writeback_failed".to_string());
    }
    if let Some(iso1) = &params.iso1 {
        let launcher = resolve_pane_launcher_default(&params.engine, deps);
        let rw = rewrite_run_session_script(
            &params.engine,
            &iso1.script_path,
            Some(&params.new_id),
            &params.extra_args,
            params.disable_native,
            launcher.as_deref(),
        );
        if !rw.ok {
            on_log(
                "隔离脚本回写失败",
                rw.reason.as_deref().unwrap_or("unknown"),
            );
            return blocked_fail(format!(
                "isolated_script_rewrite_failed: {}",
                rw.reason.as_deref().unwrap_or("unknown")
            ));
        }
    }
    let switched_agent = params.cross_engine || params.explicit_agent_choice;
    let agy_home_label_arg = |deps: &RotateDeps| -> String {
        if params.launch_engine == "agy" {
            format!(
                "codinghub.agy_home={}",
                resolve_agy_actual_home(&params.term, deps).to_string_lossy()
            )
        } else {
            "codinghub.agy_home=".to_string()
        }
    };
    let profile = params.profile_resolved.as_ref();
    let profile_kind = match profile {
        Some(p) if p.ok => p.kind.as_str(),
        _ => "",
    };
    let mut label_args: Vec<String> = Vec::new();
    if profile_kind.is_empty() {
        if params.cross_engine {
            label_args.extend([
                "agent_panel.managed=".to_string(),
                "agent_panel.profile_id=".to_string(),
                "agent_panel.profile_name=".to_string(),
                "agent_panel.instance_dir=".to_string(),
                format!("agent_panel.agent={}", params.launch_engine),
                format!("agent_panel.session_id={}", params.new_id),
            ]);
            if switched_agent {
                label_args.push(agy_home_label_arg(deps));
            }
        } else {
            label_args.push(format!("agent_panel.session_id={}", params.new_id));
            if params.explicit_agent_choice {
                label_args.push(agy_home_label_arg(deps));
            }
        }
    } else {
        let p = profile.expect("profile kind implies profile");
        if params.cross_engine {
            label_args.extend([
                "agent_panel.managed=".to_string(),
                "agent_panel.profile_id=".to_string(),
                "agent_panel.profile_name=".to_string(),
                "agent_panel.instance_dir=".to_string(),
                format!("agent_panel.agent={}", params.launch_engine),
                format!("agent_panel.session_id={}", params.new_id),
            ]);
        } else {
            label_args.push(format!("agent_panel.session_id={}", params.new_id));
        }
        if profile_kind == "native" {
            label_args.extend([
                "agent_panel.profile_id=".to_string(),
                "agent_panel.account_home=".to_string(),
                "agent_panel.instance_dir=".to_string(),
                "codinghub.agy_home=".to_string(),
            ]);
        } else {
            let acct = p.account_home.clone().unwrap_or_default();
            let inst = p.instance_dir.clone().unwrap_or_default();
            label_args.push(format!(
                "agent_panel.profile_id={}",
                params.profile_id.as_deref().unwrap_or("")
            ));
            label_args.push(format!("agent_panel.account_home={acct}"));
            label_args.push(format!("agent_panel.instance_dir={inst}"));
            if params.launch_engine == "agy" {
                label_args.push(format!("codinghub.agy_home={acct}"));
            } else {
                label_args.push("codinghub.agy_home=".to_string());
            }
        }
    }
    {
        let mut args = vec!["label".to_string(), params.term.clone()];
        args.extend(label_args);
        let label_res = deps.hc_call(&args, 15_000);
        if label_res.status != 0 {
            let detail_src = if !label_res.err.is_empty() {
                label_res.err.clone()
            } else {
                label_res.out.clone()
            };
            let detail: String = detail_src.chars().take(120).collect();
            return blocked_fail(format!("hc_label_writeback_failed: {detail}"));
        }
    }
    let _ = sync_seat_env_after_rotate(
        &SyncSeatEnvAfterRotateParams {
            root: params.root.clone(),
            role: params.role.clone(),
            engine: params.launch_engine.clone(),
            new_native_id: params.new_id.clone(),
            term: params.term.clone(),
            cross_engine: params.cross_engine,
        },
        deps,
        on_log,
    );
    if !profile_kind.is_empty() {
        let p = profile.expect("profile");
        let home_dir = deps.home_dir_path();
        let host_home = deps.host_home_path();
        let entry = if profile_kind == "native" {
            codinghub_project::roster::SeatEnv {
                name: params.role.clone(),
                engine: params.launch_engine.clone(),
                native_id: params.new_id.clone(),
                account_home: Some(
                    p.account_home
                        .clone()
                        .unwrap_or_else(|| host_home.to_string_lossy().to_string()),
                ),
                instance_dir: None,
            }
        } else {
            codinghub_project::roster::SeatEnv {
                name: params.role.clone(),
                engine: params.launch_engine.clone(),
                native_id: params.new_id.clone(),
                account_home: p.account_home.clone(),
                instance_dir: p.instance_dir.clone(),
            }
        };
        match codinghub_project::roster::upsert_roster_seat_env_with_env(
            &params.root,
            &[entry],
            &codinghub_project::roster::UpsertSeatEnvOptions {
                home_dir: Some(home_dir),
            },
            &deps.env,
        ) {
            Ok(res) if res.changed => {
                let label = if profile_kind == "native" {
                    "native".to_string()
                } else {
                    params
                        .profile_id
                        .clone()
                        .unwrap_or_else(|| profile_kind.to_string())
                };
                on_log(
                    &format!("{} 席位环境回写", params.role),
                    &format!("{label}（{}）", params.launch_engine),
                );
            }
            Ok(_) => {}
            Err(e) => {
                let detail: String = e.to_string().chars().take(160).collect();
                on_log(&format!("{} 席位环境回写失败", params.role), &detail);
            }
        }
    }
    if params.handoff_dir.join("LATEST.md").exists()
        && !patch_latest_new_session_id(&params.handoff_dir, &params.new_id, deps)
    {
        return blocked_fail("latest_new_session_patch_failed".to_string());
    }
    let mut lock_patch = Map::new();
    lock_patch.insert("phase".to_string(), Value::String("awaiting_new".to_string()));
    lock_patch.insert("phaseStartedAt".to_string(), Value::from(deps.now_ms()));
    lock_patch.insert("newNativeId".to_string(), Value::String(params.new_id.clone()));
    if params.cross_engine {
        lock_patch.insert(
            "engine".to_string(),
            Value::String(params.launch_engine.clone()),
        );
    }
    if let Err(e) = lock::write_rotate_lock(&params.root, &params.role, &Value::Object(lock_patch)) {
        return blocked_fail(format!("rotate_lock_awaiting_new_failed: {}", e.message));
    }
    // I-090: pending deletion happens only now (captured + first
    // sentence delivered + awaiting_new written). Failure paths
    // never reach here, so the draft survives for retry.
    if let Ok(pending) = handoff::pending_handoff_path(&params.root, &params.role) {
        match std::fs::remove_file(&pending) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return blocked_fail(format!("pending_handoff_delete_failed: {e}"));
            }
        }
    }
    let _ = lock::release_rotate_overlimit_hold(&params.root, &params.role);
    let tail = if params.cross_engine {
        format!("（{} → {}）", params.engine, params.launch_engine)
    } else {
        String::new()
    };
    let short: String = params.new_id.chars().take(8).collect();
    on_log(
        "会话新生手术完成",
        &format!("{} {} → {short}…{tail}（待新会话 --complete 解标）", params.role, params.old_id8),
    );
    clear_active_surgery_state(&params.root.to_string_lossy(), &params.role);
    FinalizeCapturedOutcome {
        ok: true,
        exit_code: 0,
        reason: None,
        new_native_id: Some(params.new_id.clone()),
    }
}

// ---------------------------------------------------------------------------
// Panel session deletion (rotate.mjs:4408-4505)
// ---------------------------------------------------------------------------

/// JS `SESSIONS_DELETE_ID_KEY` (internal const, C042).
pub const SESSIONS_DELETE_ID_KEY: &str = "sessionId";
/// Panel delete timeout ms (JS `PANEL_DELETE_TIMEOUT_MS`).
pub const PANEL_DELETE_TIMEOUT_MS: i64 = 10_000;

/// Resolve agent-panel unix socket (JS `resolveAgentPanelSocketPath`,
/// rotate.mjs:4440).
pub fn resolve_agent_panel_socket_path(env: &HashMap<String, String>) -> PathBuf {
    if let Some(p) = env.get("AGENT_PANEL_UNIX_SOCKET").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    let runtime_dir = env
        .get("XDG_RUNTIME_DIR")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| format!("/run/user/{}", uid_fallback()));
    Path::new(&runtime_dir).join("codinghub-agent-panel.sock")
}

fn uid_fallback() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:")
                && let Some(uid) = rest.split_whitespace().next()
                    && let Ok(uid) = uid.parse::<u32>() {
                        return uid;
                    }
        }
    }
    1000
}

/// Unix-socket HTTP round-trip for the agent-panel delete call.
/// C1475 §4.6: `timeout_ms` is a TOTAL budget covering connect +
/// write + read — every phase derives its socket timeout from the
/// same deadline, and a server dripping bytes past the deadline
/// fails instead of resetting the clock per read.
pub fn panel_unix_http(
    socket_path: &Path,
    method: &str,
    url_path: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
    timeout_ms: i64,
) -> Result<(i64, String), String> {
    use std::io::{Read, Write};
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(timeout_ms.max(1) as u64);
    let remaining = |deadline: std::time::Instant| -> Option<std::time::Duration> {
        let now = std::time::Instant::now();
        if now >= deadline {
            None
        } else {
            Some(deadline - now)
        }
    };
    // Connect phase under the same deadline: `UnixStream::connect`
    // has no timeout form in std, so it runs on a helper thread
    // whose result is awaited with the remaining budget.
    let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<std::os::unix::net::UnixStream>>();
    let path_owned = socket_path.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(std::os::unix::net::UnixStream::connect(path_owned));
    });
    let budget = remaining(deadline).ok_or_else(|| "panel_delete_timeout".to_string())?;
    let mut stream = match rx.recv_timeout(budget) {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(e.to_string()),
        Err(_) => return Err("panel_delete_timeout".to_string()),
    };
    let mut request = format!("{method} {url_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    // Write phase: chunked, deadline re-checked between chunks.
    let req_bytes = request.as_bytes();
    let mut written = 0usize;
    while written < req_bytes.len() {
        let budget = remaining(deadline).ok_or_else(|| "panel_delete_timeout".to_string())?;
        let _ = stream.set_write_timeout(Some(budget));
        let chunk_end = (written + 8192).min(req_bytes.len());
        match stream.write(&req_bytes[written..chunk_end]) {
            Ok(0) => return Err("panel_delete_timeout".to_string()),
            Ok(n) => written += n,
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = stream.flush();
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let budget = remaining(deadline).ok_or_else(|| "panel_delete_timeout".to_string())?;
        let _ = stream.set_read_timeout(Some(budget));
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                // C1448 §4.8: an oversized panel response is a
                // failure, never a truncated success.
                if raw.len() > 65_536 {
                    return Err("panel_response_too_large".to_string());
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let body_text = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| lock::decode_chunked_if_needed(b))
        .unwrap_or_default();
    Ok((status, body_text))
}

/// JS `deleteOldNativeSessionViaPanel(oldEngine, oldId, opts)`
/// (rotate.mjs:4451). Failures are returned, never thrown.
pub fn delete_old_native_session_via_panel(
    old_engine: &str,
    old_id: &str,
    deps: &RotateDeps,
    env: &HashMap<String, String>,
) -> PanelDeleteOutcome {
    let agent = if old_engine == "agy" {
        "antigravity"
    } else {
        old_engine.trim()
    }
    .to_string();
    let allowed = panel_delete_agents();
    if !allowed.contains(&agent) {
        let mut list: Vec<String> = allowed.into_iter().collect();
        list.sort();
        // JS set iteration order is insertion order; the reason
        // string joins the allowed set — keep deterministic by
        // registry order instead.
        let ordered = panel_delete_agents_ordered();
        let _ = &mut list;
        return PanelDeleteOutcome {
            ok: false,
            reason: Some(format!(
                "引擎 {} 不在 agent-panel 删除白名单（{}）",
                if agent.is_empty() { "(空)" } else { &agent },
                ordered.join("/")
            )),
            response: None,
        };
    }
    let id = old_id.trim();
    if id.is_empty() || id == "?" || id == "—" {
        return PanelDeleteOutcome {
            ok: false,
            reason: Some("old_session_id 为空，拒绝删除".to_string()),
            response: None,
        };
    }
    if let Some(f) = &deps.delete_old_session {
        return f(&agent, id);
    }
    let body = serde_json::json!({
        "items": [{ "agent": agent, SESSIONS_DELETE_ID_KEY: id }]
    })
    .to_string();
    let socket_path = resolve_agent_panel_socket_path(&deps.env_or(env));
    match panel_unix_http(
        &socket_path,
        "POST",
        "/api/v1/sessions/delete",
        Some(&body),
        &[("Content-Type", "application/json")],
        PANEL_DELETE_TIMEOUT_MS,
    ) {
        Ok((200, text)) => PanelDeleteOutcome {
            ok: true,
            reason: None,
            response: Some(text.chars().take(200).collect()),
        },
        Ok((status, text)) => PanelDeleteOutcome {
            ok: false,
            reason: Some(format!(
                "agent-panel 返回 HTTP {status}：{}",
                text.chars().take(120).collect::<String>()
            )),
            response: None,
        },
        Err(e) => PanelDeleteOutcome {
            ok: false,
            reason: Some(format!("agent-panel socket 不可达：{e}")),
            response: None,
        },
    }
}

fn panel_delete_agents_ordered() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in engine_seat_ids() {
        out.push(id.clone());
        if id == "agy" {
            out.push("antigravity".to_string());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Target profile resolution (rotate.mjs:4507-4828)
// ---------------------------------------------------------------------------

/// Profile resolver options (JS `resolveTargetProfileEnv` opts +
/// injected test seams).
#[derive(Clone, Default)]
pub struct ProfileEnvOpts {
    /// Agent-panel data dir override.
    pub agent_panel_data_dir: Option<PathBuf>,
    /// Host home override.
    pub host_home: Option<PathBuf>,
    /// Panel socket path override.
    pub panel_socket_path: Option<PathBuf>,
    /// Environment map.
    pub env: HashMap<String, String>,
    /// agy resolver override (JS `opts.resolveAgyProfileAccountHome`):
    /// returns string / object / null shapes as JSON.
    pub resolve_agy_profile: Option<StrToValueOptFn>,
    /// Instances sqlite override (JS `opts.queryInstancesProfileDir`).
    pub query_instances_profile_dir: Option<StrToValueOptFn>,
    /// Panel account-env fetch override (UDS JSON response object).
    pub request_panel_account_env: Option<StrToValueOptFn>,
}

fn profile_fail(engine: &str, profile: &str, extra: Option<&str>) -> ResolvedProfile {
    let engine_disp = if engine.is_empty() { "unknown" } else { engine };
    let profile_disp = if profile.is_empty() { "空" } else { profile };
    let error = match extra {
        Some(e) => format!("{e}（profile={profile_disp}，engine={engine_disp}）"),
        None => format!("目标副本未命中或无磁盘实体（profile={profile_disp}，engine={engine_disp}）"),
    };
    ResolvedProfile::fail("profile_not_found", error, profile, engine)
}

fn read_agent_panel_access_token(host_home: &Path, data_dir: &Path) -> String {
    let candidates = [
        host_home.join(".agent-panel").join("access_token"),
        data_dir.join("access_token"),
    ];
    for file in &candidates {
        if let Ok(text) = std::fs::read_to_string(file) {
            let token = text.trim().to_string();
            if !token.is_empty() {
                return token;
            }
        }
    }
    String::new()
}

fn resolve_profile_panel_socket_path(opts: &ProfileEnvOpts, env: &HashMap<String, String>) -> PathBuf {
    if let Some(p) = opts.panel_socket_path.as_ref().filter(|p| !p.as_os_str().is_empty()) {
        return p.clone();
    }
    if let Some(p) = env
        .get("CODINGHUB_AGENT_PANEL_SOCKET")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(p);
    }
    let xdg = env
        .get("XDG_RUNTIME_DIR")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let base = if xdg.is_empty() {
        format!("/run/user/{}", uid_fallback())
    } else {
        xdg
    };
    Path::new(&base).join("codinghub-agent-panel.sock")
}

fn interpret_account_env_result(
    got: &Value,
    host_home: &str,
    engine: &str,
) -> Option<ResolvedProfile> {
    if !got.is_object() {
        return None;
    }
    let requested = normalize_engine_for_profile_match(engine);
    let response_agent = normalize_engine_for_profile_match(
        got.get("agent").and_then(Value::as_str).unwrap_or(""),
    );
    if !requested.is_empty() && !response_agent.is_empty() && requested != response_agent {
        return Some(ResolvedProfile::fail(
            "profile_engine_mismatch",
            format!("目标副本引擎不匹配（期望 {requested}，面板返回 {response_agent}）"),
            "",
            engine,
        ));
    }
    let raw_env: Option<BTreeMap<String, String>> = got
        .get("env")
        .filter(|v| v.is_object())
        .map(|o| {
            o.as_object()
                .expect("object")
                .iter()
                .map(|(k, v)| (k.clone(), crate::traits::js_to_string(v)))
                .collect()
        });
    let raw_unset: Option<Vec<String>> = got
        .get("unsetEnv")
        .filter(|v| v.is_array())
        .map(|v| str_list(Some(v)))
        .or_else(|| {
            got.get("unset_env")
                .filter(|v| v.is_array())
                .map(|v| str_list(Some(v)))
        });
    let eff_engine = if response_agent.is_empty() {
        requested.clone()
    } else {
        response_agent.clone()
    };
    if got.get("isHostDefault") == Some(&Value::Bool(true))
        || got.get("kind").and_then(Value::as_str) == Some("native")
    {
        let fallback = build_offline_profile_env_spec(&eff_engine, "native", Some(host_home));
        return Some(ResolvedProfile {
            ok: true,
            kind: "native".to_string(),
            account_home: Some(host_home.to_string()),
            instance_dir: None,
            env: raw_env.unwrap_or(fallback.env),
            unset_env: raw_unset.unwrap_or(fallback.unset_env),
            ..Default::default()
        });
    }
    let raw_dir = got
        .get("accountHome")
        .or_else(|| got.get("accountDir"))
        .or_else(|| got.get("account_home"))
        .or_else(|| got.get("account_dir"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if raw_dir.is_empty() || !is_existing_directory_str(&raw_dir) {
        return None;
    }
    let kind = match got.get("kind").and_then(Value::as_str) {
        Some("instance") => "instance",
        Some("api_replica") => "api_replica",
        _ => "account_home",
    };
    let fallback = build_offline_profile_env_spec(&eff_engine, kind, Some(&raw_dir));
    Some(ResolvedProfile {
        ok: true,
        kind: kind.to_string(),
        account_home: Some(raw_dir.clone()),
        instance_dir: if kind == "instance" { Some(raw_dir) } else { None },
        env: raw_env.unwrap_or(fallback.env),
        unset_env: raw_unset.unwrap_or(fallback.unset_env),
        ..Default::default()
    })
}

fn interpret_agy_profile_result(got: &Value, host_home: &str) -> Option<ResolvedProfile> {
    match got {
        Value::String(s) => {
            let v = s.trim();
            if v.is_empty() {
                return None;
            }
            if v == "native" || v == "builtin-host" {
                return Some(ResolvedProfile {
                    ok: true,
                    kind: "native".to_string(),
                    account_home: Some(host_home.to_string()),
                    instance_dir: None,
                    ..Default::default()
                });
            }
            if is_existing_directory_str(v) {
                return Some(ResolvedProfile {
                    ok: true,
                    kind: "account_home".to_string(),
                    account_home: Some(v.to_string()),
                    instance_dir: None,
                    ..Default::default()
                });
            }
            None
        }
        Value::Object(_) => {
            if got.get("isHostDefault") == Some(&Value::Bool(true))
                || got.get("kind").and_then(Value::as_str) == Some("native")
            {
                return Some(ResolvedProfile {
                    ok: true,
                    kind: "native".to_string(),
                    account_home: Some(host_home.to_string()),
                    instance_dir: None,
                    ..Default::default()
                });
            }
            let home = got
                .get("accountHome")
                .or_else(|| got.get("account_home"))
                .and_then(Value::as_str);
            match home {
                Some(h) if is_existing_directory_str(h) => Some(ResolvedProfile {
                    ok: true,
                    kind: "account_home".to_string(),
                    account_home: Some(h.to_string()),
                    instance_dir: None,
                    ..Default::default()
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

fn interpret_instance_dir_result(got: &Value) -> Option<String> {
    match got {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Object(_) => got
            .get("instanceDir")
            .or_else(|| got.get("profileDir"))
            .or_else(|| got.get("profile_dir"))
            .or_else(|| got.get("accountHome"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn query_instances_profile_dir_from_sqlite(db_path: &Path, profile_id: &str) -> Option<String> {
    // JS spawns `python3 -c` read-only sqlite; keep the same seam
    // (no new dependency) with argv-array execution (no shell).
    let py = [
        "import sqlite3, sys",
        "db = sys.argv[1]",
        "pid = sys.argv[2]",
        "try:",
        "    con = sqlite3.connect('file:' + db + '?mode=ro', uri=True)",
        "    row = con.execute(\"SELECT profile_dir FROM instances WHERE profile_id = ? AND profile_dir != '' ORDER BY created_at DESC LIMIT 1\", (pid,)).fetchone()",
        "    if row and row[0]:",
        "        sys.stdout.write(str(row[0]))",
        "except Exception:",
        "    sys.exit(1)",
    ]
    .join("\n");
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(&py)
        .arg(db_path)
        .arg(profile_id)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn panel_account_env_via_uds(
    socket_path: &Path,
    profile_id: &str,
    host_home: &Path,
    data_dir: &Path,
) -> Option<Value> {
    let token = read_agent_panel_access_token(host_home, data_dir);
    let encoded = url_path_segment_encode(profile_id);
    let path = format!("/api/v1/profiles/{encoded}/account-env");
    let mut headers: Vec<(&str, String)> = vec![("Accept", "application/json".to_string())];
    let auth;
    let header_refs: Vec<(&str, &str)> = if !token.is_empty() {
        auth = format!("Bearer {token}");
        headers.push(("Authorization", auth.clone()));
        headers.iter().map(|(k, v)| (*k, v.as_str())).collect()
    } else {
        headers.iter().map(|(k, v)| (*k, v.as_str())).collect()
    };
    match panel_unix_http(socket_path, "GET", &path, None, &header_refs, 2_000) {
        Ok((200, text)) => serde_json::from_str::<Value>(&text).ok(),
        _ => None,
    }
}

fn url_path_segment_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// JS `resolveTargetProfileEnv(engine, profileId, opts)` (rotate.mjs:4702):
/// native -> panel UDS account-env -> direct dirs -> agy resolver /
/// sqlite instances -> fail-closed `profile_not_found`.
pub fn resolve_target_profile_env(
    engine: &str,
    profile_id: &str,
    opts: &ProfileEnvOpts,
) -> ResolvedProfile {
    let pid_raw = profile_id.trim().to_string();
    let host_home_path = opts
        .host_home
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(host_homedir);
    let host_home = host_home_path.to_string_lossy().to_string();
    let env = &opts.env;
    let agent_panel_data_dir = opts
        .agent_panel_data_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            env.get("AGENT_PANEL_DATA_DIR")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| host_home_path.join(".agent-panel"));
    let engine_id = engine.trim().to_string();
    if pid_raw.is_empty() {
        return profile_fail(&engine_id, &pid_raw, Some("目标副本标识为空（未命中）"));
    }
    if pid_raw == "native" || pid_raw.starts_with("builtin-host-") {
        let spec = build_offline_profile_env_spec(&engine_id, "native", Some(&host_home));
        return ResolvedProfile {
            ok: true,
            kind: "native".to_string(),
            account_home: Some(host_home.clone()),
            instance_dir: None,
            env: spec.env,
            unset_env: spec.unset_env,
            ..Default::default()
        };
    }
    if !rotate_target_profile_matches(&pid_raw) {
        return profile_fail(&engine_id, &pid_raw, Some("目标副本标识含非法字符（未命中）"));
    }
    // Step 2: panel UDS (existing socket only) or injected fetch.
    let socket_path = resolve_profile_panel_socket_path(opts, env);
    let panel_data: Option<Value> = if let Some(f) = &opts.request_panel_account_env {
        f(&pid_raw)
    } else if socket_path.exists() {
        panel_account_env_via_uds(&socket_path, &pid_raw, &host_home_path, &agent_panel_data_dir)
    } else {
        None
    };
    if let Some(data) = panel_data
        && let Some(parsed) = interpret_account_env_result(&data, &host_home, &engine_id) {
            return parsed;
        }
    // Step 3: direct directory hits (safe single-segment names).
    if !pid_raw.contains('/') && !pid_raw.contains('\\') && !pid_raw.contains("..") {
        let norm_eng = normalize_engine_for_profile_match(&engine_id);
        if !norm_eng.is_empty() {
            let unified_dir = if pid_raw == "account-api" && (norm_eng == "claude" || norm_eng == "codex") {
                agent_panel_data_dir.join(format!("{norm_eng}-accounts")).join("account-api")
            } else {
                agent_panel_data_dir.join("accounts").join(&norm_eng).join(&pid_raw)
            };
            if unified_dir.is_dir() {
                let kind = if pid_raw == "account-api" { "api_replica" } else { "account_home" };
                let unified_s = unified_dir.to_string_lossy().to_string();
                let spec = build_offline_profile_env_spec(&norm_eng, kind, Some(&unified_s));
                return ResolvedProfile {
                    ok: true,
                    kind: kind.to_string(),
                    account_home: Some(unified_s),
                    instance_dir: None,
                    env: spec.env,
                    unset_env: spec.unset_env,
                    ..Default::default()
                };
            }
        }
        let account_dir = agent_panel_data_dir.join("antigravity-accounts").join(&pid_raw);
        if account_dir.is_dir() {
            let dir_s = account_dir.to_string_lossy().to_string();
            let spec = build_offline_profile_env_spec(
                if engine_id.is_empty() { "agy" } else { &engine_id },
                "account_home",
                Some(&dir_s),
            );
            return ResolvedProfile {
                ok: true,
                kind: "account_home".to_string(),
                account_home: Some(dir_s),
                instance_dir: None,
                env: spec.env,
                unset_env: spec.unset_env,
                ..Default::default()
            };
        }
        let instance_dir = agent_panel_data_dir.join("instances").join(&pid_raw);
        if instance_dir.is_dir() {
            let dir_s = instance_dir.to_string_lossy().to_string();
            let spec = build_offline_profile_env_spec(&engine_id, "instance", Some(&dir_s));
            return ResolvedProfile {
                ok: true,
                kind: "instance".to_string(),
                account_home: Some(dir_s.clone()),
                instance_dir: Some(dir_s),
                env: spec.env,
                unset_env: spec.unset_env,
                ..Default::default()
            };
        }
    }
    // Step 4: agy resolver / sqlite instances.
    if engine_id == "agy" || engine_id == "antigravity" {
        if let Some(f) = &opts.resolve_agy_profile
            && let Some(got) = f(&pid_raw)
                && let Some(parsed) = interpret_agy_profile_result(&got, &host_home) {
                    return parsed;
                }
        return profile_fail(&engine_id, &pid_raw, Some("agy 副本解析未命中"));
    }
    if let Some(f) = &opts.query_instances_profile_dir {
        if let Some(got) = f(&pid_raw)
            && let Some(dir) = interpret_instance_dir_result(&got)
                && is_existing_directory_str(&dir) {
                    return ResolvedProfile {
                        ok: true,
                        kind: "instance".to_string(),
                        account_home: Some(dir.clone()),
                        instance_dir: Some(dir),
                        ..Default::default()
                    };
                }
        return profile_fail(&engine_id, &pid_raw, Some("实例副本解析未命中"));
    }
    let db_path = agent_panel_data_dir.join("agent_panel.db");
    if db_path.exists() {
        if let Some(dir) = query_instances_profile_dir_from_sqlite(&db_path, &pid_raw)
            && is_existing_directory_str(&dir) {
                return ResolvedProfile {
                    ok: true,
                    kind: "instance".to_string(),
                    account_home: Some(dir.clone()),
                    instance_dir: Some(dir),
                    ..Default::default()
                };
            }
        return profile_fail(&engine_id, &pid_raw, Some("实例副本解析未命中"));
    }
    profile_fail(&engine_id, &pid_raw, Some("目标副本不存在"))
}

/// JS `buildProfileResolverOpts(deps)` (internal, rotate.mjs:4820).
pub fn build_profile_resolver_opts(deps: &RotateDeps) -> ProfileEnvOpts {
    let mut out = deps.profile_env_opts.clone();
    if out.agent_panel_data_dir.is_none() {
        out.agent_panel_data_dir = None; // flat deps keys below
    }
    if out.host_home.is_none() {
        out.host_home = deps.host_home.clone();
    }
    if out.env.is_empty() {
        out.env = deps.env.clone();
    }
    out
}

// ---------------------------------------------------------------------------
// Old-session cleanup gates (rotate.mjs:4831-4902)
// ---------------------------------------------------------------------------

/// Cleanup-gates parameters (JS opts object).
#[derive(Debug, Clone, Default)]
pub struct CleanupGatesParams {
    /// Lifecycle state (`rotating` etc; `None` = JS null).
    pub state: Option<String>,
    /// Rotate lock JSON.
    pub lock: Option<Value>,
    /// LATEST YAML head metadata.
    pub latest_meta: BTreeMap<String, String>,
    /// Terminal observation (pre-unlock snapshot).
    pub g: RotateTermObs,
    /// Old engine.
    pub old_engine: Option<String>,
    /// Old session id.
    pub old_id: Option<String>,
    /// New engine.
    pub new_engine: Option<String>,
    /// New session id.
    pub new_id: Option<String>,
    /// Handoff dir.
    pub handoff_dir: PathBuf,
}

/// Cleanup-gates outcome (JS `{ok, reason}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupGatesOutcome {
    /// Whether all five gates pass.
    pub ok: bool,
    /// First failing gate reason (empty on success).
    pub reason: String,
}

fn new_session_on_disk(
    new_engine: Option<&str>,
    new_id: &str,
    g: &RotateTermObs,
    deps: &RotateDeps,
) -> bool {
    let engine = new_engine.unwrap_or("");
    if engine == "agy" {
        let home = g
            .fg_pid
            .and_then(|pid| deps.read_proc_env(pid, "HOME", &deps.proc_root_path()))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| deps.host_home_path());
        let conv_db = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("conversations")
            .join(format!("{new_id}.db"));
        let brain = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(new_id);
        return conv_db.exists() || brain.exists();
    }
    match &deps.native_file_exists {
        Some(f) => f(engine, new_id),
        None => crate::revive::native_file_exists(
            Some(engine),
            Some(new_id),
            &crate::revive::NativeProbe::default(),
        ),
    }
}

/// JS `evaluateOldSessionCleanupGates({...})` (rotate.mjs:4863):
/// five hard gates before the old native session may be deleted.
pub fn evaluate_old_session_cleanup_gates(
    params: &CleanupGatesParams,
    deps: &RotateDeps,
) -> CleanupGatesOutcome {
    let fail = |reason: String| CleanupGatesOutcome {
        ok: false,
        reason,
    };
    // Gate 1: lock awaiting_new, not blocked, lifecycle rotating.
    let lock_phase = params
        .lock
        .as_ref()
        .and_then(|l| l.get("phase"))
        .and_then(Value::as_str)
        .unwrap_or("无锁");
    let lock_blocked = params
        .lock
        .as_ref()
        .and_then(|l| l.get("blocked"))
        == Some(&Value::Bool(true));
    let state_disp = params.state.as_deref().unwrap_or("null");
    if !(params.state.as_deref() == Some("rotating") && lock_phase == "awaiting_new" && !lock_blocked) {
        let blocked_suffix = if lock_blocked { "、blocked=true" } else { "" };
        return fail(format!(
            "锁态非 awaiting_new（lifecycle={state_disp}、phase={lock_phase}{blocked_suffix}）"
        ));
    }
    // Gate 2: new id non-empty and on disk.
    let new_id = params.new_id.as_deref().unwrap_or("").trim();
    if new_id.is_empty() || new_id == "?" || new_id == "—" {
        return fail("new_session_id 为空".to_string());
    }
    if !new_session_on_disk(params.new_engine.as_deref(), new_id, &params.g, deps) {
        let short: String = new_id.chars().take(12).collect();
        return fail(format!(
            "新会话 {short}… 在 {} 盘上不存在",
            params.new_engine.as_deref().unwrap_or("?")
        ));
    }
    // Gate 3: old id non-empty and different.
    let old_id = params.old_id.as_deref().unwrap_or("").trim();
    if old_id.is_empty() || old_id == "?" || old_id == "—" {
        return fail("old_session_id 为空".to_string());
    }
    if old_id == new_id {
        let short: String = old_id.chars().take(12).collect();
        return fail(format!(
            "old_session_id 与 new_session_id 相同（{short}…），拒绝删除"
        ));
    }
    // Gate 4: terminal live, new engine foreground, old process dead.
    let g = &params.g;
    if g.error || g.state.as_deref() != Some("live") {
        let why = if g.error {
            g.error_display()
        } else {
            g.state.clone().unwrap_or_else(|| "未知".to_string())
        };
        return fail(format!("终端不在线（{why}）"));
    }
    let new_engine_str = params.new_engine.as_deref().unwrap_or("");
    if !is_target_engine_running(g, get_engine_spec(new_engine_str)) {
        return fail(format!(
            "新引擎 {} 未在前台运行",
            params.new_engine.as_deref().unwrap_or("?")
        ));
    }
    let mut iso_opts: BTreeMap<String, String> = BTreeMap::new();
    let agy_home = g
        .labels
        .get("codinghub.agy_home")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            g.fg_pid
                .and_then(|pid| deps.read_proc_env(pid, "HOME", &deps.proc_root_path()))
                .filter(|s| !s.is_empty())
        });
    if let Some(v) = agy_home {
        iso_opts.insert("agyHome".to_string(), v);
    }
    for (key, var) in [
        ("claudeConfigDir", "CLAUDE_CONFIG_DIR"),
        ("codexHome", "CODEX_HOME"),
        ("kimiHome", "KIMI_CODE_HOME"),
    ] {
        if let Some(v) = g
            .fg_pid
            .and_then(|pid| deps.read_proc_env(pid, var, &deps.proc_root_path()))
            .filter(|s| !s.is_empty())
        {
            iso_opts.insert(key.to_string(), v);
        }
    }
    let old_alive = match &deps.native_process_alive {
        Some(f) => f(
            params.old_engine.as_deref().unwrap_or(""),
            old_id,
            &iso_opts,
        ),
        None => crate::revive::native_process_alive(
            params.old_engine.as_deref(),
            Some(old_id),
            &crate::revive::NativeProbe {
                agy_home: iso_opts.get("agyHome").cloned(),
                home: None,
                host_home: None,
                claude_config_dir: iso_opts.get("claudeConfigDir").cloned().map(PathBuf::from),
                codex_home: iso_opts.get("codexHome").cloned(),
                kimi_home: iso_opts.get("kimiHome").cloned(),
                grok_home: None,
                proc_root: deps.proc_root_path(),
            },
        ),
    };
    if old_alive {
        let short: String = old_id.chars().take(12).collect();
        return fail(format!(
            "老原生进程仍存活（{} {short}…），严禁删除",
            params.old_engine.as_deref().unwrap_or("?")
        ));
    }
    // Gate 5: archive snapshot exists and is non-empty.
    let snap_name = params
        .latest_meta
        .get("handoff_snapshot")
        .cloned()
        .unwrap_or_default();
    if snap_name.is_empty()
        || snap_name.contains('/')
        || snap_name.contains('\\')
        || snap_name.contains("..")
    {
        return fail(format!(
            "handoff_snapshot 非法或缺失（{}）",
            if snap_name.is_empty() { "空" } else { &snap_name }
        ));
    }
    let snap_size = std::fs::metadata(params.handoff_dir.join("archive").join(&snap_name))
        .map(|m| m.len())
        .unwrap_or(0);
    if snap_size == 0 {
        return fail(format!("归档快照 archive/{snap_name} 不存在或为空"));
    }
    CleanupGatesOutcome {
        ok: true,
        reason: String::new(),
    }
}

// ---------------------------------------------------------------------------
// execSurgery (rotate.mjs:3414-4232)
// ---------------------------------------------------------------------------

/// JS `MAIL_AWAIT_MS()` (rotate.mjs:141): explicit env override >
/// HC_BIN harness 1ms > PTY send timeout 75000.
pub fn mail_await_ms(deps: &RotateDeps) -> i64 {
    if let Some(raw) = deps.env.get("ROTATE_MAIL_AWAIT_MS") {
        return raw.trim().parse::<f64>().ok().map(|v| v as i64).unwrap_or(0);
    }
    if deps.hc_bin_present() {
        1
    } else {
        75_000
    }
}

/// C1448 §4.9: first-sentence wait is capped at 180s regardless
/// of explicit overrides.
pub const FIRST_SENTENCE_WAIT_CAP_MS: i64 = 180_000;

fn first_sentence_wait_ms(deps: &RotateDeps) -> i64 {
    if let Some(v) = deps.first_sentence_wait_ms.filter(|v| *v >= 0) {
        return v.min(FIRST_SENTENCE_WAIT_CAP_MS);
    }
    if let Some(raw) = deps.env.get("ROTATE_FIRST_SENTENCE_WAIT_MS")
        && let Ok(v) = raw.trim().parse::<f64>()
            && v.is_finite() && v >= 0.0 {
                return (v as i64).min(FIRST_SENTENCE_WAIT_CAP_MS);
            }
    if deps.hc_bin_present() {
        0
    } else {
        180_000
    }
}

fn first_sentence_poll_ms(deps: &RotateDeps) -> i64 {
    deps.first_sentence_poll_ms.filter(|v| *v >= 0).unwrap_or(200)
}

fn first_sentence_retry_ms(deps: &RotateDeps) -> i64 {
    deps.env.get("ROTATE_FIRST_SENTENCE_RETRY_MS")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v as i64).max(50))
        .unwrap_or(3_000)
}

fn first_sentence_initial_await_ms(deps: &RotateDeps) -> i64 {
    if deps.env.contains_key("ROTATE_MAIL_AWAIT_MS") || deps.hc_bin_present() { mail_await_ms(deps) } else { mail_await_ms(deps).min(10_000) }
}

fn is_first_sentence_delivered(
    letter: Option<&Value>,
    first_sent: &DeliverOutcome,
    first_sent_start_ms: i64,
) -> bool {
    let Some(letter) = letter else {
        return false;
    };
    if letter.get("state").and_then(Value::as_str) == Some("delivered") {
        return true;
    }
    let notified_at = letter.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0);
    if notified_at <= 0 {
        return false;
    }
    if first_sent.deduped && notified_at < first_sent_start_ms {
        return false;
    }
    true
}

struct WaitFirstOutcome {
    ok: bool,
    completed_by_signal: bool,
    detail: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn wait_first_sentence_delivered(
    root: &Path,
    role: &str,
    letter_id: Option<&str>,
    first_sent: &DeliverOutcome,
    first_sent_start_ms: i64,
    rotate_id: &str,
    first_sentence: &str,
    retry_opts: &DeliverCallOpts,
    deps: &RotateDeps,
) -> WaitFirstOutcome {
    let wait_ms = first_sentence_wait_ms(deps).min(FIRST_SENTENCE_WAIT_CAP_MS);
    let poll_ms = first_sentence_poll_ms(deps);
    let retry_ms = first_sentence_retry_ms(deps);
    // C1448 §4.9: the wait runs on the REAL clock (a frozen/injected
    // deps clock must never spin forever) with a hard cap; the
    // deps-clock deadline is kept so fake-clock tests still expire
    // deterministically. Whichever fires first ends the wait.
    let deadline = deps.now_ms() + wait_ms;
    let real_deadline = crate::traits::now_ms() + wait_ms;
    let mut last_retry_deps_ms = deps.now_ms();
    let mut last_retry_real_ms = crate::traits::now_ms();
    let read_letter = |_deps: &RotateDeps| -> Option<Value> {
        letter_id.and_then(|id| lock::read_mail_record(root, role, id))
    };
    let mut letter = read_letter(deps);
    loop {
        if is_first_sentence_delivered(letter.as_ref(), first_sent, first_sent_start_ms) {
            return WaitFirstOutcome {
                ok: true,
                completed_by_signal: false,
                detail: None,
            };
        }
        if !root.as_os_str().is_empty() && !role.is_empty() {
            let cur_lock = lock::read_rotate_lock(root, role);
            match &cur_lock {
                None => {
                    return WaitFirstOutcome {
                        ok: true,
                        completed_by_signal: true,
                        detail: None,
                    }
                }
                Some(l) => {
                    let lock_rotate_id = l.get("rotateId").and_then(Value::as_str).unwrap_or("");
                    if !rotate_id.is_empty()
                        && !lock_rotate_id.is_empty()
                        && lock_rotate_id != rotate_id
                    {
                        return WaitFirstOutcome {
                            ok: true,
                            completed_by_signal: true,
                            detail: None,
                        };
                    }
                }
            }
        }
        if let Some(l) = &letter
            && l.get("state").and_then(Value::as_str) == Some("dead") {
                let detail = l
                    .get("deadReason")
                    .and_then(Value::as_str)
                    .unwrap_or("dead")
                    .to_string();
                return WaitFirstOutcome {
                    ok: false,
                    completed_by_signal: false,
                    detail: Some(detail),
                };
            }
        let now = deps.now_ms();
        let real_now = crate::traits::now_ms();
        if now >= deadline || real_now >= real_deadline {
            let detail = letter
                .as_ref()
                .and_then(|l| {
                    l.get("holdReason")
                        .and_then(Value::as_str)
                        .or_else(|| l.get("state").and_then(Value::as_str))
                        .map(str::to_string)
                })
                .or_else(|| first_sent.reason.clone())
                .unwrap_or_else(|| "timeout".to_string());
            return WaitFirstOutcome {
                ok: false,
                completed_by_signal: false,
                detail: Some(detail),
            };
        }
        if deps.deliver_system_now.is_none()
            && let Some(id) = letter_id
            && let Some(l) = &letter
        {
            let st = l.get("state").and_then(Value::as_str).unwrap_or("");
            let hr = l.get("holdReason").and_then(Value::as_str).unwrap_or("");
            let uncertain = hr == "submit_uncertain" || hr.contains("_scrub_");
            if st == "queued"
                && !uncertain
                && !matches!(hr, "system_notify_manual" | "system_notify_failed" | "manual_clear")
                && (now - last_retry_deps_ms >= retry_ms || real_now - last_retry_real_ms >= retry_ms)
            {
                (last_retry_deps_ms, last_retry_real_ms) = (now, real_now);
                let mut r_opts = retry_opts.clone();
                r_opts.await_ms = r_opts.await_ms.min(5_000);
                let _ = lock::redeliver_system_letter_prefer_server(root, role, id, first_sentence, &r_opts, deps);
                letter = read_letter(deps);
                continue;
            }
        }
        let sleep_for = poll_ms
            .min((deadline - now).max(1))
            .min((real_deadline - real_now).max(1));
        if !deps.sleep_interruptible_ms(sleep_for) {
            return WaitFirstOutcome {
                ok: false,
                completed_by_signal: false,
                detail: Some(WORKER_SIGNAL_ABORT_REASON.to_string()),
            };
        }
        letter = read_letter(deps);
    }
}

/// JS `adoptHint(role)` (internal, rotate.mjs:174).
pub fn adopt_hint(role: &str) -> String {
    format!("可由宿主机 human 执行 codinghub rotate {role} --adopt 收尾")
}

struct FirstVerifyOutcome {
    ok: bool,
    reason: Option<String>,
    completed_by_signal: bool,
}

#[allow(clippy::too_many_arguments)]
fn deliver_and_verify_first_sentence(
    root: &Path,
    role: &str,
    first_sentence: &str,
    term: &str,
    launch_engine: &str,
    switch_start_ms: i64,
    fresh_new_id: Option<&str>,
    rotate_id: &str,
    deps: &RotateDeps,
    on_log: &LogFn,
    detached_worker: bool,
) -> FirstVerifyOutcome {
    let _ = lock::cleanup_stale_rotate_blockers_for_new_session(
        root,
        role,
        switch_start_ms,
        fresh_new_id,
        Some(on_log),
    );
    let first_sent_start_ms = deps.now_ms();
    let opts = DeliverCallOpts {
        await_ms: first_sentence_initial_await_ms(deps),
        from: "rotate".to_string(),
        mail_type: Some("rotate_first_sentence".to_string()),
        engine: Some(launch_engine.to_string()),
        term: Some(term.to_string()),
        session_scoped: false,
        bound_native_id: None,
        urgent: true,
        fresh_pre_captured_id: fresh_new_id.map(str::to_string),
        env: deps.env.clone(),
        detached_worker,
    };
    let first_sent = match &deps.deliver_system_now {
        Some(f) => f(root, role, first_sentence, &opts, deps),
        None => lock::deliver_system_now_prefer_server(root, role, first_sentence, &opts, deps),
    };
    if !first_sent.ok {
        on_log(
            "接棒首句未即时投递",
            &format!(
                "信件 {} 留局（{}），投递员将补投",
                first_sent.id.as_deref().unwrap_or("?"),
                first_sent
                    .dead
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or("courier_hold")
            ),
        );
    }
    let first_letter = first_sent
        .id
        .as_ref()
        .and_then(|id| lock::read_mail_record(root, role, id));
    let mut delivered = is_first_sentence_delivered(first_letter.as_ref(), &first_sent, first_sent_start_ms);
    let mut detail = first_letter
        .as_ref()
        .and_then(|l| {
            l.get("deadReason")
                .and_then(Value::as_str)
                .or_else(|| l.get("holdReason").and_then(Value::as_str))
                .or_else(|| l.get("state").and_then(Value::as_str))
                .map(str::to_string)
        })
        .or_else(|| first_sent.reason.clone())
        .unwrap_or_else(|| "timeout".to_string());
    if !delivered && first_letter.as_ref().and_then(|l| l.get("state")).and_then(Value::as_str) == Some("dead") {
        detail = first_letter
            .as_ref()
            .and_then(|l| l.get("deadReason"))
            .and_then(Value::as_str)
            .unwrap_or("dead")
            .to_string();
    } else if !delivered && first_letter.is_none() && first_sent.ok {
        // Legacy mock compat (JS): `{ok:true,id}` without a filed
        // letter counts as instantly delivered.
        delivered = true;
    } else if !delivered {
        let waited = wait_first_sentence_delivered(
            root,
            role,
            first_sent.id.as_deref(),
            &first_sent,
            first_sent_start_ms,
            rotate_id,
            first_sentence,
            &opts,
            deps,
        );
        if waited.completed_by_signal {
            return FirstVerifyOutcome {
                ok: true,
                reason: None,
                completed_by_signal: true,
            };
        }
        delivered = waited.ok;
        detail = waited.detail.unwrap_or_else(|| "timeout".to_string());
    }
    if !delivered {
        let wait_explicit = deps.first_sentence_wait_ms.is_some()
            || deps.env.contains_key("ROTATE_FIRST_SENTENCE_WAIT_MS");
        if deps.hc_bin_present() && !wait_explicit {
            on_log(
                "接棒首句未送达（HC_BIN 测试隔离兼容）",
                &format!("{detail}；继续抓新原生 ID"),
            );
        } else {
            let reason = format!("first_sentence_undelivered:{detail}；{}", adopt_hint(role));
            on_log("接棒首句未送达", &reason);
            return FirstVerifyOutcome {
                ok: false,
                reason: Some(reason),
                completed_by_signal: false,
            };
        }
    }
    FirstVerifyOutcome {
        ok: true,
        reason: None,
        completed_by_signal: false,
    }
}

fn capture_omp_snapshot_default(
    home: &Path,
    config_path: Option<&Path>,
) -> Option<OmpSnapshot> {
    let resolved = codinghub_engines::resolve_omp_config_path(
        None,
        Some(home),
        config_path,
    );
    let path = PathBuf::from(&resolved);
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => match std::fs::read_to_string(&path) {
            Ok(content) => Some(OmpSnapshot {
                config_path: Some(path),
                content: Some(content),
                error: None,
            }),
            Err(e) => Some(OmpSnapshot {
                config_path: Some(path),
                content: None,
                error: Some(e.to_string()),
            }),
        },
        Ok(_) => Some(OmpSnapshot {
            config_path: Some(path),
            content: None,
            error: Some("config.yml 不是普通文件".to_string()),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(OmpSnapshot {
            config_path: Some(path),
            content: None,
            error: None,
        }),
        Err(e) => Some(OmpSnapshot {
            config_path: Some(path),
            content: None,
            error: Some(e.to_string()),
        }),
    }
}

fn restore_omp_snapshot_default(snap: &OmpSnapshot) -> OmpRestoreOutcome {
    let Some(path) = &snap.config_path else {
        return OmpRestoreOutcome {
            ok: false,
            changed: false,
            error: Some("无效的 omp 配置快照".to_string()),
        };
    };
    if let Some(err) = &snap.error {
        return OmpRestoreOutcome {
            ok: false,
            changed: false,
            error: Some(err.clone()),
        };
    }
    let current = std::fs::read_to_string(path).ok();
    match &snap.content {
        None => {
            if current.is_some() {
                let _ = std::fs::remove_file(path);
                return OmpRestoreOutcome {
                    ok: true,
                    changed: true,
                    error: None,
                };
            }
            OmpRestoreOutcome {
                ok: true,
                changed: false,
                error: None,
            }
        }
        Some(content) => {
            if current.as_deref() == Some(content.as_str()) {
                return OmpRestoreOutcome {
                    ok: true,
                    changed: false,
                    error: None,
                };
            }
            match lock::atomic_write_text(path, content) {
                Ok(()) => OmpRestoreOutcome {
                    ok: true,
                    changed: true,
                    error: None,
                },
                Err(e) => OmpRestoreOutcome {
                    ok: false,
                    changed: false,
                    error: Some(e.message.clone()),
                },
            }
        }
    }
}

/// Exec-surgery parameters (JS destructured opts).
#[derive(Debug, Clone, Default)]
pub struct ExecSurgeryParams {
    /// Project root.
    pub root: PathBuf,
    /// Target member (roster row snapshot).
    pub member: codinghub_project::roster::RosterMember,
    /// Rotate lock JSON.
    pub lock: Value,
    /// Hard-fallback flag.
    pub hard_fallback: bool,
    /// Full-access tier.
    pub full_access: bool,
    /// Explicit target override `{engine,model,effort,profile}`.
    pub target: Option<Value>,
    /// Roster mode override.
    pub mode: Option<String>,
    /// Parsed roster override.
    pub roster: Option<codinghub_project::roster::Roster>,
    /// Pre-resolved profile (prepare/force cache).
    pub resolved_profile: Option<ResolvedProfile>,
    /// Independent-worker execution (C1460 §1): system letters go
    /// enqueue → `mail.systemNow`, never direct terminal delivery.
    pub detached_worker: bool,
}

/// Exec-surgery outcome (JS return object flattened).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecSurgeryOutcome {
    /// Whether the surgery succeeded.
    pub ok: bool,
    /// Exit code (0 / 2 / 7 ...).
    pub exit_code: i64,
    /// Failure reason.
    pub reason: Option<String>,
    /// Pre-stop failure marker.
    pub pre_stop_fail: Option<bool>,
    /// Blocked marker.
    pub blocked: Option<bool>,
    /// Rolled-back marker.
    pub rolled_back: Option<bool>,
    /// Machine code.
    pub code: Option<String>,
    /// New native id on success.
    pub new_native_id: Option<String>,
}

impl From<FinalizeFailedOutcome> for ExecSurgeryOutcome {
    fn from(f: FinalizeFailedOutcome) -> Self {
        let code = f
            .extra
            .as_object()
            .and_then(|o| o.get("code"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let rolled_back = f
            .extra
            .as_object()
            .and_then(|o| o.get("rolledBack"))
            .and_then(Value::as_bool);
        Self {
            ok: false,
            exit_code: f.exit_code,
            reason: Some(f.reason),
            pre_stop_fail: f.pre_stop_fail,
            blocked: f.blocked,
            rolled_back,
            code,
            new_native_id: None,
        }
    }
}

fn lock_str(lock: &Value, key: &str) -> Option<String> {
    lock.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn lock_i64(lock: &Value, key: &str) -> Option<i64> {
    lock.get(key).and_then(Value::as_i64)
}

/// JS `execSurgery({...})` (rotate.mjs:3414): lock -> switching,
/// archive-first file writes (never touches processes), stop old,
/// relaunch, verify first sentence, capture new id, finalize.
/// Every process-level failure lands through
/// [`finalize_failed_surgery`] with the JS `sessionMutated`
/// split (untouched -> clear lock; mutated -> blocked lock), and
/// handoff documents (`LATEST.md` / `archive/` / `.pending-handoff.md`)
/// are never deleted on failure paths.
#[allow(clippy::too_many_lines)]
pub fn exec_surgery(
    params: &ExecSurgeryParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> ExecSurgeryOutcome {
    let root = params.root.clone();
    if let Err(e) =
        codinghub_project::test_guard::assert_writable_root(&root, "rotate.execSurgery", None)
    {
        on_log("rotate.execSurgery 测试守卫拒绝", &e.message);
        return ExecSurgeryOutcome {
            ok: false,
            exit_code: i64::from(e.exit_code),
            reason: Some(e.message.clone()),
            code: Some(e.code.clone()),
            ..Default::default()
        };
    }
    let switch_start_ms = deps.now_ms();
    let member = &params.member;
    let role = member.role.clone();
    let mut parsed_roster: Option<codinghub_project::roster::Roster> = params
        .roster
        .clone()
        .or_else(|| deps.roster.clone());
    if parsed_roster.is_none() && root.join("ledger").join("roster.md").exists() {
        parsed_roster = codinghub_project::roster::parse_roster(&root).ok();
    }
    let disable_native = crate::revive::has_enabled_subcli_for_member(
        parsed_roster.as_ref(),
        if member.name.is_empty() { &role } else { &member.name },
    );
    // C1507: no starter rotate script path is resolved any more; the
    // hard-fallback body and first sentence render
    // `codinghub rotate <role> --complete` directly.
    let lock = &params.lock;
    let term = lock_str(lock, "hcTerm")
        .or_else(|| member.hc_term.clone().filter(|s| !s.is_empty() && s != "—"))
        .unwrap_or_default();
    let engine = member
        .engine
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| lock_str(lock, "engine"))
        .unwrap_or_else(|| "claude".to_string());
    let old_native_id = lock_str(lock, "oldNativeId");
    let prior_native_id = old_native_id.clone();
    let old_id8 = handoff::session_id8(old_native_id.as_deref());
    set_active_surgery_state(ActiveSurgeryState {
        root: root.to_string_lossy().to_string(),
        role: role.clone(),
        lock_path: handoff::get_handoff_dir(&root, &role)
            .ok()
            .map(|d| d.join(ROTATE_LOCK_FILENAME)),
        hc_term: Some(term.clone()),
        session_mutated: false,
        release_keeps: None,
        keep_enabled_by_surgery: deps
            .worker_signal
            .as_ref()
            .map(|c| c.keep_enabled_by_surgery.clone())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
    });
    // C1484 §1 checkpoint: a stop requested before the surgery
    // really starts aborts here, before any lock/terminal step.
    if let Some(outcome) =
        worker_signal_abort_outcome(&root, &role, &term, deps, on_log, None)
    {
        return outcome;
    }

    // Target resolution (before any file/process mutation).
    let lock_target = lock
        .get("target")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut target_spec = lock_target.as_object().cloned().unwrap_or_default();
    if let Some(t) = params.target.as_ref().and_then(Value::as_object) {
        for (k, v) in t {
            target_spec.insert(k.clone(), v.clone());
        }
    }
    let target_spec_value = Value::Object(target_spec.clone());
    let target_engine_opt = target_spec_value
        .get("engine")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cross_engine = target_engine_opt
        .as_ref()
        .is_some_and(|e| e != &engine);
    let launch_engine = if cross_engine {
        target_engine_opt.clone().unwrap_or_else(|| engine.clone())
    } else {
        engine.clone()
    };
    let explicit_agent_choice = target_engine_opt.is_some();
    if cross_engine && get_engine_spec(&launch_engine).is_none() {
        on_log("未知目标引擎", &launch_engine);
        let outcome = finalize_failed_surgery(
            &FinalizeFailedParams {
                root: Some(root.clone()),
                role: role.clone(),
                hc_term: Some(term.clone()),
                reason: format!("未知目标引擎: {launch_engine}"),
                session_mutated: false,
                ..Default::default()
            },
            deps,
            Some(on_log),
        );
        return outcome.into();
    }
    let g0 = deps.hc_get_obs(&term);
    // Profile resolution (fail-closed before stopping anything).
    let target_profile_id = target_spec_value
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut resolved_profile_local: Option<ResolvedProfile> = None;
    if !target_profile_id.is_empty() {
        let resolved = match &params.resolved_profile {
            Some(p) if p.ok => p.clone(),
            _ => resolve_target_profile_env(
                &launch_engine,
                &target_profile_id,
                &build_profile_resolver_opts(deps),
            ),
        };
        if !resolved.ok {
            let code = resolved.code.clone().unwrap_or_else(|| "profile_not_found".to_string());
            let detail = resolved.error.clone().unwrap_or_else(|| {
                format!("未命中/无磁盘实体（profile={target_profile_id}，engine={launch_engine}）")
            });
            let reason = format!(
                "目标副本解析失败（--profile {target_profile_id}，engine={launch_engine}，code={code}）：{detail}"
            );
            on_log("目标副本解析失败（Fail-Closed）", &reason);
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 2,
                reason: Some(reason),
                code: Some(code),
                ..Default::default()
            });
        }
        resolved_profile_local = Some(resolved);
    } else if !cross_engine && !terminal_uses_isolated_instance(&g0) {
        let imp_eng = engine.trim().to_string();
        if IMPLICIT_SEAT_PROFILE_ENGINES.contains(&imp_eng.as_str()) {
            let host_home_for_implicit = deps.host_home_path();
            let cfg_var = engine_config_dir_env_var(&imp_eng);
            let mut proc_config_dir: Option<String> = None;
            if let Some(var) = cfg_var
                && let Some(fg_pid) = g0.fg_pid {
                    proc_config_dir = deps.read_proc_env(fg_pid, var, &deps.proc_root_path());
                }
            let persisted = crate::seat_env::find_persisted_seat_env(
                &crate::seat_env::PersistedSeatEnvSource::Root(root.clone()),
                Some(if member.name.is_empty() { &role } else { &member.name }),
                Some(&imp_eng),
                None,
                &host_home_for_implicit,
                &deps.env,
            );
            let implicit = resolve_implicit_seat_profile(&ImplicitSeatProfileParams {
                engine: imp_eng.clone(),
                launch_engine: Some(launch_engine.clone()),
                cross_engine: false,
                explicit_profile: String::new(),
                labels: BTreeMap::new(),
                proc_config_dir,
                persisted_seat_env: persisted,
                host_home: Some(host_home_for_implicit),
                env: deps.env.clone(),
                ..Default::default()
            });
            if !implicit.ok {
                let code = implicit.code.clone().unwrap_or_else(|| "account_home_missing".to_string());
                let reason = format!(
                    "席位独立账号不可用（{}，engine={imp_eng}）：{}",
                    code,
                    implicit.reason.clone().unwrap_or_default()
                );
                on_log("席位独立账号不可用（停旧前拒绝）", &reason);
                return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                    ok: false,
                    exit_code: 2,
                    reason: Some(reason),
                    code: Some(code),
                    ..Default::default()
                });
            }
            if let Some(p) = implicit.profile {
                resolved_profile_local = Some(p);
            }
        }
    }
    let rotate_id = lock_str(lock, "rotateId").unwrap_or_else(|| generate_rotate_id(deps.now_ms()));
    let now_switch = deps.now_ms();
    {
        let mut patch = Map::new();
        patch.insert("phase".to_string(), Value::String("switching".to_string()));
        patch.insert("phaseStartedAt".to_string(), Value::from(now_switch));
        patch.insert("heartbeatAt".to_string(), Value::from(now_switch));
        patch.insert("pid".to_string(), Value::from(std::process::id() as i64));
        if let Some(st) = lock::current_self_start_time(&deps.proc_root_path()) {
            patch.insert("startTime".to_string(), Value::String(st));
        }
        patch.insert("rotateId".to_string(), Value::String(rotate_id.clone()));
        patch.insert(
            "oldFgPid".to_string(),
            g0.fg_pid.map(Value::from).unwrap_or(Value::Null),
        );
        patch.insert(
            "startedAt".to_string(),
            Value::from(lock_i64(lock, "startedAt").unwrap_or(now_switch)),
        );
        patch.insert(
            "mode".to_string(),
            Value::String(lock_str(lock, "mode").unwrap_or_else(|| "auto".to_string())),
        );
        if let Err(e) = lock::write_rotate_lock(&root, &role, &Value::Object(patch)) {
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 7,
                reason: Some(format!("rotate 锁写入失败（switching）: {}", e.message)),
                ..Default::default()
            });
        }
    }
    // ---- Archive-first file writes (no process touched yet) ----
    // C1475 §1.2: snapshot unconditionally — agy same-engine
    // restarts previously skipped the snapshot, so capture could
    // mistake a historical agy session for the new one. With the
    // exclude set always taken, capture only accepts ids born
    // after this point.
    let should_snapshot = true;
    let pre_existing_ids: Option<HashSet<String>> = if should_snapshot {
        let list_ctx = ListSessionsCtx {
            pid: g0.pid,
            fg_pid: g0.fg_pid,
            term_pid: g0.pid,
            // C1490 §V.4: full-history snapshot, no directory filter.
            cwd: None,
            fg_argv: g0.fg_argv.clone(),
            // Seat account home first when the pane carries it.
            home: g0.labels
                .get("agent_panel.account_home")
                .map(PathBuf::from),
            proc_root: Some(deps.proc_root_path()),
            native_id: None,
        };
        let ids = match &deps.list_engine_session_ids {
            Some(f) => f(&launch_engine, &list_ctx),
            None => list_engine_session_ids_default(&launch_engine, &list_ctx, deps),
        };
        Some(ids.into_iter().collect())
    } else {
        None
    };
    let git = handoff::collect_git_info(&root);
    let agy_label_home: Option<PathBuf> = if engine == "agy" {
        g0.labels
            .get("codinghub.agy_home")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|raw| {
                codinghub_project::roster::expand_tilde(&raw, &deps.host_home_path())
                    .map(PathBuf::from)
            })
    } else {
        None
    };
    let proc_home = g0
        .fg_pid
        .and_then(|pid| deps.read_proc_env(pid, "HOME", &deps.proc_root_path()))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let runtime_home: Option<PathBuf> = proc_home.or(agy_label_home);
    let measure_ctx = ListSessionsCtx {
        native_id: old_native_id.clone(),
        cwd: Some(
            g0.cwd
                .clone()
                .map(PathBuf::from)
                .or_else(|| member.home.clone().filter(|s| !s.is_empty() && s != "—").map(PathBuf::from))
                .unwrap_or_else(|| root.clone()),
        ),
        fg_pid: g0.fg_pid,
        term_pid: g0.pid,
        fg_argv: g0.fg_argv.clone(),
        home: runtime_home.clone(),
        proc_root: Some(deps.proc_root_path()),
        pid: g0.pid,
    };
    let storage = match &deps.measure_session_storage {
        Some(f) => Some(f(&engine, &measure_ctx)),
        None => Some(measure_session_storage_default(&engine, &measure_ctx, deps)),
    };
    let mut jsonl_path: Option<PathBuf> = storage.as_ref().and_then(|s| s.jsonl_path.clone());
    if jsonl_path.is_none()
        && let Some(old_id) = old_native_id.as_deref() {
            jsonl_path = match &deps.resolve_transcript_path {
                Some(f) => f(&engine, old_id, &measure_ctx),
                None => resolve_session_transcript_path_default(
                    &engine,
                    old_id,
                    runtime_home.as_deref(),
                    None,
                    deps,
                ),
            };
        }
    // Runtime model/effort inheritance.
    let extra_args: Vec<String>;
    let mut current_runtime: (Option<String>, Option<String>) = (None, None);
    let mut startup_runtime: (Option<String>, Option<String>) = (None, None);
    let mut _model_or_effort_changed = false;
    {
        let home_for_probe = runtime_home.clone().or_else(|| Some(deps.host_home_path()));
        let mut pre_screen_text = String::new();
        if let Some(f) = &deps.hc_read {
            pre_screen_text = f(&term);
        }
        let runtime_ctx = RuntimeProbeInputs {
            fg_argv: g0.fg_argv.clone(),
            fg_pid: g0.fg_pid,
            jsonl_path: jsonl_path.clone(),
            session_id: old_native_id.clone(),
            cwd: Some(root.to_path_buf()),
            home: home_for_probe.clone(),
            screen_text: if pre_screen_text.is_empty() { None } else { Some(pre_screen_text) },
            read_settings: true,
            ..Default::default()
        };
        let target_model = target_spec_value
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let target_effort_raw = target_spec_value
            .get("effort")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut runtime: (Option<String>, Option<String>) = (None, None);
        if !cross_engine {
            let mut inputs = runtime_ctx.clone();
            inputs.explicit_model = target_model.clone();
            inputs.explicit_effort = target_effort_raw.clone();
            runtime = extract_session_runtime(&engine, &inputs, deps);
            current_runtime = if target_model.is_some() || target_effort_raw.is_some() {
                let mut bare = runtime_ctx.clone();
                bare.explicit_model = None;
                bare.explicit_effort = None;
                extract_session_runtime(&engine, &bare, deps)
            } else {
                runtime.clone()
            };
            let startup_inputs = RuntimeProbeInputs {
                fg_argv: g0.fg_argv.clone(),
                fg_pid: g0.fg_pid,
                home: home_for_probe.clone(),
                read_settings: true,
                ..Default::default()
            };
            startup_runtime = extract_session_runtime(&engine, &startup_inputs, deps);
        }
        let mut model = target_model.clone().or_else(|| runtime.0.clone());
        let mut effort = target_effort_raw.clone().or_else(|| runtime.1.clone());
        if let Some(eff) = &effort {
            let validated = codinghub_engines::validate_engine_effort(&launch_engine, Some(eff));
            if validated.is_none() && target_effort_raw.is_some() {
                let slice: String = eff.chars().take(40).collect();
                on_log("非法思考等级已丢弃", &format!("{launch_engine} {slice}"));
            }
            effort = validated;
        }
        if !cross_engine {
            let target_effort = target_effort_raw
                .as_deref()
                .and_then(|e| codinghub_engines::validate_engine_effort(&launch_engine, Some(e)));
            let cur_model_key = current_runtime
                .0
                .as_deref()
                .map(codinghub_engines::normalize_model_compare_key)
                .unwrap_or_default();
            let start_model_key = startup_runtime
                .0
                .as_deref()
                .map(codinghub_engines::normalize_model_compare_key)
                .unwrap_or_default();
            let cur_effort_key = current_runtime
                .1
                .as_deref()
                .map(codinghub_engines::normalize_model_compare_key)
                .unwrap_or_default();
            let start_effort_key = startup_runtime
                .1
                .as_deref()
                .map(codinghub_engines::normalize_model_compare_key)
                .unwrap_or_default();
            _model_or_effort_changed = (target_model.is_some()
                && target_model != current_runtime.0)
                || (target_effort_raw.is_some() && target_effort != current_runtime.1)
                || cur_model_key != start_model_key
                || cur_effort_key != start_effort_key;
        }
        extra_args = codinghub_engines::build_model_effort_args(
            &launch_engine,
            model.as_deref(),
            effort.as_deref(),
            );
        if !extra_args.is_empty() {
            on_log(
                "模型/思考等级注入",
                &format!("{launch_engine} {}", quote_join(&extra_args)),
            );
        }
        let _ = &mut model;
    }
    let handoff_dir = match handoff::ensure_handoff_dirs(&root, &role) {
        Ok(d) => d,
        Err(e) => {
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 7,
                reason: Some(e.message.clone()),
                ..Default::default()
            });
        }
    };
    let handoff_snap = super::blue_green::HandoffSnapshot::capture(&handoff_dir);
    let now_ms_stamp = deps.now_ms();
    let stamp = handoff::archive_stamp(now_ms_stamp);
    let iso = crate::traits::millis_to_iso(now_ms_stamp);
    let transcript_file = format!("{stamp}-{old_id8}-transcript.md");
    let handoff_file = format!("{stamp}-{old_id8}-handoff.md");
    // Redaction gate (C1274): failure skips that file and all later
    // archive writes, surgery continues with hard fallback.
    let mut redact_failed = false;
    let mut cleaned: Option<String> = None;
    match handoff::clean_transcript_to_markdown(&engine, jsonl_path.as_deref().unwrap_or(Path::new("")), &handoff::CleanTranscriptOpts::default()) {
        Some(text) => {
            cleaned = Some(text);
        }
        None => {
            let skip_detail = if let Some(path) = &jsonl_path {
                format!("清洗失败或无可用行：{}", path.display())
            } else {
                "未定位到旧 transcript JSONL".to_string()
            };
            on_log("清洗稿跳过", &skip_detail);
        }
    }
    if let Some(text) = cleaned.clone() {
        match redact_for_archive(deps, &mut redact_failed, "transcript", &text, on_log) {
            Some(redacted) => {
                // C1448 §3.2: transcript write failure aborts BEFORE
                // the old process is stopped (it stays usable).
                if let Err(e) = lock::atomic_write_text(
                    &handoff_dir.join("archive").join(&transcript_file),
                    &redacted,
                ) {
                    handoff_snap.restore();
                    return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                        ok: false,
                        exit_code: 7,
                        reason: Some(format!("转录清洗稿写盘失败: {}", e.message)),
                        ..Default::default()
                    });
                }
                cleaned = Some(redacted.clone());
            }
            None => {
                cleaned = None;
            }
        }
    }
    // Inherited subjective on hard fallback.
    let mut inherited_latest_subjective = String::new();
    if params.hard_fallback
        && let Ok(prev_latest_text) = std::fs::read_to_string(handoff_dir.join("LATEST.md")) {
            let prev_body = handoff::extract_subjective_from_snapshot(&prev_latest_text);
            if !prev_body.is_empty() {
                inherited_latest_subjective =
                    handoff::annotate_inherited_subjective(&prev_body, &prev_latest_text);
            }
        }
    let preserve_latest_subjective = params.hard_fallback && !inherited_latest_subjective.is_empty();
    if preserve_latest_subjective {
        on_log(
            "硬兜底保留 LATEST 主观正文",
            "既有 LATEST.md 含主观热记忆，本轮沿用原文不覆盖为客观简报",
        );
    }
    let effective_hard_fallback = params.hard_fallback && !preserve_latest_subjective;
    let subjective: String = if effective_hard_fallback {
        String::new()
    } else if preserve_latest_subjective {
        inherited_latest_subjective.clone()
    } else {
        handoff::pending_handoff_path(&root, &role)
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
    };
    let lock_mode = lock_str(lock, "mode").unwrap_or_else(|| "auto".to_string());
    let assemble_opts = handoff::AssembleOpts {
        ts: stamp.clone(),
        iso: iso.clone(),
        role: role.clone(),
        engine: launch_engine.clone(),
        previous_engine: if cross_engine { engine.clone() } else { String::new() },
        mode: lock_mode,
        old_session_id: old_native_id.clone().unwrap_or_default(),
        new_session_id: String::new(),
        jsonl_path: jsonl_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        storage: storage.clone(),
        git: git.clone(),
        subjective: subjective.clone(),
        hard_fallback: effective_hard_fallback,
        handoff_dir: handoff_dir.clone(),
        archive_dir: Some(handoff_dir.join("archive")),
        handoff_file: Some(handoff_file.clone()),
        transcript_file: cleaned.as_ref().map(|_| transcript_file.clone()),
        max_bytes: None,
    };
    if !redact_failed {
        let snapshot_text = handoff::assemble_handoff_markdown(&handoff::AssembleOpts {
            max_bytes: Some(usize::MAX),
            ..assemble_opts.clone()
        });
        if let Some(redacted) = redact_for_archive(deps, &mut redact_failed, "handoff", &snapshot_text, on_log)
            && let Err(e) = lock::atomic_write_text(&handoff_dir.join("archive").join(&handoff_file), &redacted)
        {
            handoff_snap.restore();
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 7,
                reason: Some(format!("归档快照写盘失败: {}", e.message)),
                ..Default::default()
            });
        }
    }
    {
        let raw_topic = handoff::first_topic_sentence(&subjective, 80);
        if let Some(redacted_topic) = redact_for_archive(deps, &mut redact_failed, "archive-index-topic", &raw_topic, on_log)
            && let Err(e) = handoff::append_archive_index_row(
                &handoff_dir,
                &stamp,
                &old_id8,
                &engine,
                git.head.as_deref().unwrap_or(""),
                &redacted_topic,
                &handoff_file,
            )
        {
            handoff_snap.restore();
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 7,
                reason: Some(format!("归档索引写盘失败: {}", e.message)),
                ..Default::default()
            });
        }
    }
    if !redact_failed {
        let latest_text = handoff::assemble_handoff_markdown(&assemble_opts);
        if let Some(redacted) = redact_for_archive(deps, &mut redact_failed, "LATEST", &latest_text, on_log)
            && let Err(e) = lock::atomic_write_text(&handoff_dir.join("LATEST.md"), &redacted)
        {
            handoff_snap.restore();
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 7,
                reason: Some(format!("LATEST.md 写盘失败: {}", e.message)),
                ..Default::default()
            });
        }
    }
    // C1448 §3.5: a failed/empty first-sentence render aborts
    // BEFORE stopping the old process — never proceeds with an
    // empty string. (`require_first_sentence` is unit-tested with
    // injected Err/empty inputs in block8.)
    let first_sentence = match require_first_sentence(
        handoff::build_first_sentence(
            &role,
            &root,
            &old_id8,
            params.hard_fallback,
            cleaned.as_ref().map(|_| transcript_file.as_str()),
            &handoff::FirstSentenceOpts::default(),
        )
        .map_err(|e| e.message.clone()),
    ) {
        Ok(s) => s,
        Err(reason) => {
            handoff_snap.restore();
            return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
                ok: false,
                exit_code: 7,
                reason: Some(reason),
                ..Default::default()
            });
        }
    };
    let _pre_captured_id: Option<String> = None;
    // C1484 §1 checkpoint: stop before any terminal-affecting step
    // if the signal arrived during the prep steps above.
    if let Some(outcome) =
        worker_signal_abort_outcome(&root, &role, &term, deps, on_log, None)
    {
        handoff_snap.restore();
        return outcome;
    }
    // C1460 §2: hold the pane's delivery + typing locks across every
    // terminal-affecting step below (in-place `/new`, stop-old,
    // launch-new); the RAII guard releases on any return or panic.
    let bg_on = !cross_engine && codinghub_engines::resolve_launch_prompt_spec(&launch_engine).mode != codinghub_engines::LaunchPromptMode::No;
    let run_bg = |_guard: Option<&lock::SurgeryTerminalGuard>| {
        let out = super::blue_green::run_same_engine_blue_green(super::blue_green::BlueGreenCtx {
            root: &root, role: &role, old_term: &term, engine: &engine, launch_engine: &launch_engine,
            explicit_agent_choice, old_native_id: old_native_id.as_deref(), prior_native_id: prior_native_id.as_deref(),
            g0: &g0, extra_args: &extra_args, full_access: params.full_access, disable_native, first_sentence: &first_sentence,
            rotate_id: &rotate_id, handoff_dir: &handoff_dir, switch_start_ms, pre_existing_ids: pre_existing_ids.as_ref(),
            target_profile_id: &target_profile_id, resolved_profile: resolved_profile_local.as_ref(), deps, on_log,
        });
        if !out.ok { handoff_snap.restore(); }
        out
    };
    if bg_on && super::blue_green_ops::is_term_explicitly_missing(deps, &term, &g0) {
        return run_bg(None);
    }
    let Some(mut surgery_terminal_guard) =
        lock::SurgeryTerminalGuard::acquire(deps, &term, &role)
    else {
        handoff_snap.restore();
        return fail_pre_stop_surgery(&root, &role, &term, deps, on_log, ExecSurgeryOutcome {
            ok: false,
            exit_code: 7,
            reason: Some("pty_lock acquire failed: 停旧前中止".to_string()),
            ..Default::default()
        });
    };
    // Stage 206-S1 (R2 #6): hold `t_old` delivery lock across same-engine Blue-Green too;
    // `t_old` stays 100% live and untouched until all 5 gates pass (INV-BG-1).
    if bg_on {
        return run_bg(Some(&surgery_terminal_guard));
    }
    exec_surgery_stop_and_relaunch(StopRelaunchCtx {
        root: &root,
        role: &role,
        term: &term,
        engine: &engine,
        launch_engine: &launch_engine,
        cross_engine,
        explicit_agent_choice,
        old_native_id: old_native_id.as_deref(),
        prior_native_id: prior_native_id.as_deref(),
        old_id8: &old_id8,
        g0: &g0,
        extra_args: &extra_args,
        disable_native,
        full_access: params.full_access,
        handoff_dir: &handoff_dir,
        first_sentence: &first_sentence,
        rotate_id: &rotate_id,
        switch_start_ms,
        target_profile_id: &target_profile_id,
        resolved_profile: resolved_profile_local.as_ref(),
        pre_existing_ids: pre_existing_ids.as_ref(),
        stamp: &stamp,
        deps,
        on_log,
        detached_worker: params.detached_worker,
        surgery_terminal_guard: &mut surgery_terminal_guard,
    })
}


/// C1448 §3.5: a rendered first sentence must be present and
/// non-empty before surgery may stop the old process. Errors and
/// empty renders become pre-stop aborts (never an empty string
/// flowing downstream).
pub fn require_first_sentence(
    rendered: Result<String, String>,
) -> Result<String, String> {
    match rendered {
        Ok(s) if !s.trim().is_empty() => Ok(s),
        Ok(_) => Err("first_sentence_render_empty: 首句渲染为空，停旧前中止".to_string()),
        Err(e) => Err(format!("first_sentence_render_failed: {e}（停旧前中止）")),
    }
}

fn fail_pre_stop_surgery(
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    on_log: &LogFn,
    mut outcome: ExecSurgeryOutcome,
) -> ExecSurgeryOutcome {
    let _ = lock::delete_rotate_lock(root, role);
    let _ = lock::set_hc_lifecycle_deps(deps, term, Some(""));
    clear_active_surgery_state(&root.to_string_lossy(), role);
    on_log(
        "停旧前预检失败，已清锁并恢复生命周期标签",
        outcome.reason.as_deref().unwrap_or(""),
    );
    outcome.pre_stop_fail = Some(true);
    outcome
}

/// Cooperative worker-signal checkpoint (C1484 §1): when the
/// detached worker's [`super::worker::WorkerSignalController`]
/// (installed into `deps.worker_signal` by the worker wrapper)
/// has a stop requested, the surgery stops *itself* at this step
/// boundary and performs the single claimed finalization —
/// `finalize_failed_surgery` with the active state's
/// mutated/release-keeps split (untouched sessions clear
/// lock+label, mutated sessions land blocked, held keeps are
/// released) — then sets the controller's done flag so the signal
/// side's timed wait returns without touching the lock. Returns
/// `Some(outcome)` iff a stop was requested (the caller returns
/// it immediately); `None` when no stop is pending (including
/// every non-detached-worker path, where no controller exists).
/// If the signal-side fallback already claimed the one
/// finalization, this thread stands down and returns the same
/// aborted outcome without mutating the lock a second time.
pub(super) fn worker_signal_abort_outcome(
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    on_log: &LogFn,
    release_keeps: Option<ReleaseKeepFn>,
) -> Option<ExecSurgeryOutcome> {
    let controller = deps.worker_signal.clone()?;
    if !controller.is_stop_requested() {
        return None;
    }
    let reason = WORKER_SIGNAL_ABORT_REASON.to_string();
    on_log(WORKER_SIGNAL_ABORT_CODE, &reason);
    let active = active_surgery_state()
        .filter(|s| s.root == root.to_string_lossy() && s.role == role);
    let session_mutated = active.as_ref().is_some_and(|s| s.session_mutated);
    let release_keeps =
        release_keeps.or_else(|| active.and_then(|s| s.release_keeps));
    if !controller.claim_finalize() {
        // The signal-side fallback owns the one finalization;
        // never mutate the lock from this thread as well.
        return Some(ExecSurgeryOutcome {
            ok: false,
            exit_code: 7,
            reason: Some(reason),
            code: Some(WORKER_SIGNAL_ABORT_CODE.to_string()),
            pre_stop_fail: if session_mutated { None } else { Some(true) },
            blocked: if session_mutated { Some(true) } else { None },
            ..Default::default()
        });
    }
    let mut extra = Map::new();
    extra.insert(
        "code".to_string(),
        Value::String(WORKER_SIGNAL_ABORT_CODE.to_string()),
    );
    let outcome = finalize_failed_surgery(
        &FinalizeFailedParams {
            root: Some(root.to_path_buf()),
            role: role.to_string(),
            hc_term: Some(term.to_string()),
            reason,
            session_mutated,
            release_keeps,
            extra: Some(Value::Object(extra)),
            ..Default::default()
        },
        deps,
        Some(on_log),
    );
    let outcome: ExecSurgeryOutcome = outcome.into();
    controller.mark_done();
    Some(outcome)
}

fn redact_for_archive(
    deps: &RotateDeps,
    failed: &mut bool,
    label: &str,
    text: &str,
    on_log: &LogFn,
) -> Option<String> {
    if *failed {
        return None;
    }
    match deps.redact_with(text) {
        Ok(r) => Some(r),
        Err(e) => {
            *failed = true;
            let detail: String = e.chars().take(200).collect();
            on_log("密钥抹除失败，跳过存档写盘", &format!("{label}：{detail}"));
            None
        }
    }
}

pub(crate) fn record_seat_runtime_best_effort(root: &Path, deps: &RotateDeps, on_log: &LogFn, stage: &str) {
    let env_btree = deps.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let get_terminal = deps.hc_get.clone().map(|f| Arc::new(move |term: &str| Some(f(term).to_terminal_observation())) as crate::seat_runtime::GetTerminalFn);
    let read_screen = deps.hc_read.clone().map(|f| Arc::new(move |term: &str| f(term)) as crate::seat_runtime::ReadScreenFn);
    let home = deps.home_dir_path().to_string_lossy().to_string();
    let probe_member: crate::seat_runtime::ProbeMemberFn = Arc::new(move |_, p| crate::seat_runtime::ProbeOverrides { home: Some(p.home.clone().or_else(|| Some(home.clone()))), ..Default::default() });
    let opts = crate::seat_runtime::PollOptions { env: Some(env_btree), proc_root: Some(deps.proc_root_path()), home_dir: Some(deps.home_dir_path()),
        terminal_io: Some(deps.terminal_io.clone()), get_terminal, read_screen, probe_member: Some(probe_member), ..Default::default() };
    let result = crate::seat_runtime::poll_project_seat_runtime(root, &opts);
    if !result.ok { on_log(&format!("{stage}席位模型补记失败（忽略）"), &result.error.unwrap_or_default()); }
}

struct StopRelaunchCtx<'a> {
    root: &'a Path,
    role: &'a str,
    term: &'a str,
    engine: &'a str,
    launch_engine: &'a str,
    cross_engine: bool,
    explicit_agent_choice: bool,
    old_native_id: Option<&'a str>,
    prior_native_id: Option<&'a str>,
    old_id8: &'a str,
    g0: &'a RotateTermObs,
    extra_args: &'a [String],
    disable_native: bool,
    full_access: bool,
    handoff_dir: &'a Path,
    first_sentence: &'a str,
    rotate_id: &'a str,
    switch_start_ms: i64,
    target_profile_id: &'a str,
    resolved_profile: Option<&'a ResolvedProfile>,
    pre_existing_ids: Option<&'a HashSet<String>>,
    stamp: &'a str,
    deps: &'a RotateDeps,
    on_log: &'a LogFn,
    detached_worker: bool,
    surgery_terminal_guard: &'a mut lock::SurgeryTerminalGuard,
}

#[allow(clippy::too_many_lines)]
fn exec_surgery_stop_and_relaunch(ctx: StopRelaunchCtx<'_>) -> ExecSurgeryOutcome {
    let root = ctx.root;
    let role = ctx.role;
    let term = ctx.term;
    let deps = ctx.deps;
    let on_log = ctx.on_log;
    // C1484 §1 checkpoint: a stop requested during the in-place
    // attempt / fallback handling lands before stop-old touches
    // any process.
    if let Some(outcome) =
        worker_signal_abort_outcome(root, role, term, deps, on_log, None)
    {
        return outcome;
    }
    record_seat_runtime_best_effort(root, deps, on_log, "停旧前");
    let stop = match &deps.stop_engine {
        Some(f) => f(term, ctx.g0.fg_pid),
        None => stop_old_foreground(
            deps,
            term,
            ctx.g0.fg_pid,
            ctx.g0.pid,
            on_log,
            Some(ctx.g0.argv_text()),
        ),
    };
    if !stop.ok {
        let reason = stop.reason.clone().unwrap_or_else(|| "stop_failed".to_string());
        on_log("停旧失败", &reason);
        if stop.pre_stop_fail == Some(true) {
            let mut extra = Map::new();
            if let Some(code) = &stop.code {
                extra.insert("code".to_string(), Value::String(code.clone()));
            }
            let outcome = finalize_failed_surgery(
                &FinalizeFailedParams {
                    root: Some(root.to_path_buf()),
                    role: role.to_string(),
                    hc_term: Some(term.to_string()),
                    reason,
                    session_mutated: false,
                    extra: Some(Value::Object(extra)),
                    ..Default::default()
                },
                deps,
                Some(on_log),
            );
            return outcome.into();
        }
        mark_active_session_mutated(&root.to_string_lossy(), role, None);
        let outcome = finalize_failed_surgery(
            &FinalizeFailedParams {
                root: Some(root.to_path_buf()),
                role: role.to_string(),
                hc_term: Some(term.to_string()),
                reason,
                session_mutated: true,
                ..Default::default()
            },
            deps,
            Some(on_log),
        );
        return outcome.into();
    }
    mark_active_session_mutated(&root.to_string_lossy(), role, None);
    // Keep-release registry (D-107).
    let keep_releases: Arc<Mutex<Vec<ReleaseKeepFn>>> =
        Arc::new(Mutex::new(Vec::new()));
    if let Some(rel) = &stop.release_keep {
        keep_releases.lock().expect("keep releases").push(rel.clone());
    }
    let release_all_keeps: ReleaseKeepFn = {
        let store = keep_releases.clone();
        Arc::new(move || {
            let drained: Vec<ReleaseKeepFn> = {
                let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *guard)
            };
            for rel in drained {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rel()));
            }
        })
    };
    mark_active_session_mutated(
        &root.to_string_lossy(),
        role,
        Some(release_all_keeps.clone()),
    );
    // C1484 §1 checkpoint: stop-old has landed (session mutated,
    // keeps held) — a pending stop aborts before relaunch as a
    // blocked surgery, releasing the held keeps exactly once.
    if let Some(outcome) = worker_signal_abort_outcome(
        root,
        role,
        term,
        deps,
        on_log,
        Some(release_all_keeps.clone()),
    ) {
        return outcome;
    }
    let _ = lock::reset_seat_notifications_on_session_change(
        root,
        role,
        ctx.prior_native_id,
        None,
        ctx.switch_start_ms,
    );
    let g1 = deps.hc_get_obs(term);
    let reset_pid = stop.new_pid.or(g1.pid).or(ctx.g0.pid).unwrap_or(0);
    reset_shell_pty(reset_pid, Some(deps));
    let iso1: Option<InstanceScript> = if ctx.cross_engine || !ctx.target_profile_id.is_empty() {
        None
    } else {
        resolve_instance_script(&g1.labels, &g1.fg_argv, &g1.argv)
    };
    if let Some(iso) = &iso1 {
        let launcher = resolve_pane_launcher_default(ctx.engine, deps);
        let rw = rewrite_run_session_script(
            ctx.engine,
            &iso.script_path,
            None,
            ctx.extra_args,
            ctx.disable_native,
            launcher.as_deref(),
        );
        if !rw.ok {
            on_log("隔离脚本剥参失败", rw.reason.as_deref().unwrap_or("unknown"));
            let outcome = finalize_failed_surgery(
                &FinalizeFailedParams {
                    root: Some(root.to_path_buf()),
                    role: role.to_string(),
                    hc_term: Some(term.to_string()),
                    reason: rw.reason.unwrap_or_else(|| "rewrite_failed".to_string()),
                    session_mutated: true,
                    release_keeps: Some(release_all_keeps.clone()),
                    ..Default::default()
                },
                deps,
                Some(on_log),
            );
            return outcome.into();
        }
    }
    // Mail inject resolution.
    let mut mail_inject: Option<MailInjectPlan> = None;
    let explicit_inject = deps.mail_inject.clone();
    // C1448 §3.6: an inject plan whose files never landed on disk
    // must NOT be launched — the launch proceeds without inject.
    let inject_cwd = ctx
        .g0
        .cwd
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    let plan_files_landed = |plan: &MailInjectPlan| -> bool {
        if plan.files.is_empty() {
            return true;
        }
        match crate::revive::materialize_mail_inject_files(&plan.files, &inject_cwd) {
            Ok(written) => !written.is_empty(),
            Err(e) => {
                let detail: String = e.chars().take(200).collect();
                on_log("邮局注入文件落盘失败（降级为不带注入启动）", &detail);
                false
            }
        }
    };
    let pane_launcher_path = resolve_pane_launcher_default(ctx.launch_engine, deps);
    match explicit_inject {
        Some(Some(plan)) => {
            if plan_files_landed(&plan) {
                mail_inject = Some(plan);
            } else {
                on_log("邮局注入计划未落盘，本次不带注入启动", ctx.launch_engine);
            }
        }
        Some(None) => {}
        None => {
            if iso1.is_none()
                && !deps.hc_bin_present()
                && deps.enable_mail_inject != Some(false)
            {
                let mail_opts = codinghub_engines::MailInjectOptions {
                    seat_key: Some(role.to_string()),
                    project_root: Some(root.to_path_buf()),
                    cwd: ctx.g0.cwd.clone().map(PathBuf::from).or_else(|| Some(root.to_path_buf())),
                    pane_wrapped: pane_launcher_path.is_some(),
                    ..Default::default()
                };
                match codinghub_engines::assemble_mail_channel_inject(
                    ctx.launch_engine,
                    "rotate",
                    &mail_opts,
                ) {
                    Ok(plan) => {
                        // C1448 §3.6: only launch WITH inject when
                        // its files actually landed on disk.
                        if plan.files.is_empty() {
                            mail_inject = Some(plan);
                        } else {
                            match crate::revive::materialize_mail_inject_files(&plan.files, &inject_cwd) {
                                Ok(written) if !written.is_empty() => {
                                    let names: Vec<String> = written
                                        .iter()
                                        .map(|p| p.to_string_lossy().to_string())
                                        .collect();
                                    on_log(
                                        "邮局注入文件落盘",
                                        &format!("{} 个：{}", written.len(), names.join(", ")),
                                    );
                                    mail_inject = Some(plan);
                                }
                                Ok(_) => {
                                    on_log("邮局注入文件未落盘，本次不带注入启动", ctx.launch_engine);
                                }
                                Err(e) => {
                                    let detail: String = e.chars().take(200).collect();
                                    on_log("邮局注入文件落盘失败（降级为不带注入启动）", &detail);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let detail: String = e.to_string().chars().take(200).collect();
                        on_log("邮局通道注入失败（降级继续）", &detail);
                        mail_inject = None;
                    }
                }
            }
        }
    }
    let built = build_relaunch_command(&BuildRelaunchParams {
        engine: ctx.engine.to_string(),
        launch_engine: Some(ctx.launch_engine.to_string()),
        cross_engine: ctx.cross_engine,
        explicit_agent_choice: ctx.explicit_agent_choice,
        iso1: iso1.clone(),
        fg_argv: ctx.g0.fg_argv.clone(),
        labels: g1.labels.clone(),
        full_access: ctx.full_access,
        disable_native: ctx.disable_native,
        extra_args: ctx.extra_args.to_vec(),
        mail_inject,
        profile_resolved: ctx.resolved_profile.cloned(),
        pane_launcher_path,
        env: deps.env.clone(),
        ..Default::default()
    });
    if !built.ok {
        on_log(
            "无可用全新启动命令",
            &format!(
                "引擎 {} 无 fgArgv 且无 resumeCmd 模板",
                ctx.launch_engine
            ),
        );
        let outcome = finalize_failed_surgery(
            &FinalizeFailedParams {
                root: Some(root.to_path_buf()),
                role: role.to_string(),
                hc_term: Some(term.to_string()),
                reason: built.reason.clone().unwrap_or_else(|| "no_launch_command".to_string()),
                session_mutated: true,
                release_keeps: Some(release_all_keeps.clone()),
                ..Default::default()
            },
            deps,
            Some(on_log),
        );
        return outcome.into();
    }
    let launch_cmd = built.cmd.unwrap_or_default();
    // omp config guard snapshot.
    let rotate_spec_launch = get_rotate_spec(ctx.launch_engine);
    let preserve_config_yml = rotate_spec_launch
        .as_ref()
        .map(|s| s.preserve_config_yml)
        .unwrap_or(false);
    let model_flag = "--model";
    let has_model_arg = ctx
        .extra_args
        .iter()
        .any(|a| a == model_flag || a.starts_with(&format!("{model_flag}=")))
        || regex::Regex::new(&format!(r"(?:^|\s){}(?:\s|=|$)", regex::escape(model_flag)))
            .map(|re| re.is_match(&launch_cmd))
            .unwrap_or(false);
    let mut omp_snapshot: Option<OmpSnapshot> = None;
    if preserve_config_yml && has_model_arg {
        let home = deps
            .omp_config_home
            .clone()
            .unwrap_or_else(|| deps.host_home_path());
        let snap = match &deps.capture_omp_snapshot {
            Some(f) => f(Some(&home)),
            None => capture_omp_snapshot_default(&home, deps.omp_config_path.as_deref()),
        };
        if let Some(s) = snap {
            if let Some(err) = &s.error {
                on_log(
                    "omp config.yml 快照失败",
                    &err.chars().take(160).collect::<String>(),
                );
            }
            omp_snapshot = Some(s);
        }
    }
    let restore_omp = |snap: &mut Option<OmpSnapshot>, deps: &RotateDeps, on_log: &LogFn| {
        let Some(s) = snap.take() else {
            return;
        };
        let res = match &deps.restore_omp_snapshot {
            Some(f) => f(&s),
            None => restore_omp_snapshot_default(&s),
        };
        if !res.ok {
            on_log(
                "omp config.yml 还原失败",
                res.error
                    .as_deref()
                    .unwrap_or("unknown")
                    .chars()
                    .take(160)
                    .collect::<String>()
                    .as_str(),
            );
        } else if res.changed {
            on_log("omp config.yml 已还原", "用户默认模型未被 --model 改写");
        }
    };
    // C1484 §1 checkpoint: last step boundary before the launch
    // command is written to the pane.
    if let Some(outcome) = worker_signal_abort_outcome(
        root,
        role,
        term,
        deps,
        on_log,
        Some(release_all_keeps.clone()),
    ) {
        return outcome;
    }
    // Launch + wait (with one fg_not_started retry).
    enum LaunchSection {
        Ready,
        NotReady(WaitForegroundOutcome),
        Bail(ExecSurgeryOutcome),
    }
    let launch_and_wait = |deps: &RotateDeps, term: &str, launch_cmd: &str, on_log: &LogFn| -> HcResult {
        let g_cur = deps.hc_get_obs(term);
        reset_shell_pty(g_cur.pid.unwrap_or(0), Some(deps));
        match &deps.clear_terminal_draft {
            Some(f) => f(term),
            None => {
                let _ = on_log;
                if deps.hc.is_some() {
                    let _ = deps.hc_call(
                        &["keys".to_string(), term.to_string(), "ctrl+c".to_string()],
                        10_000,
                    );
                }
            }
        }
        deps.hc_call(
            &[
                "send".to_string(),
                term.to_string(),
                wrap_shell_reset_command(&format!(" {launch_cmd}")),
            ],
            75_000,
        )
    };
    let section: LaunchSection = {
        let sent = launch_and_wait(deps, term, &launch_cmd, on_log);
        let mut fg_ready: WaitForegroundOutcome;
        if sent.status != 0 {
            on_log(
                "首次发送启动命令失败，转入二次复位重试与回滚保护",
                &{
                        let s = if !sent.err.is_empty() { sent.err.clone() } else { sent.out.clone() };
                        s.chars().take(120).collect::<String>()
                    }.to_string(),
            );
            fg_ready = WaitForegroundOutcome {
                ok: false,
                stage: Some("fg_not_started".to_string()),
                reason: Some("向原壳发送启动命令失败".to_string()),
            };
        } else {
            fg_ready = wait_engine_foreground(deps, term, ctx.launch_engine);
        }
        let mut bail: Option<ExecSurgeryOutcome> = None;
        if !fg_ready.ok && fg_ready.stage.as_deref() == Some("fg_not_started") {
            on_log("新引擎首次拉起失败，执行二次 PTY 复位重试", fg_ready.reason.as_deref().unwrap_or(""));
            let g_retry = deps.hc_get_obs(term);
            let mut retry_reason = fg_ready.reason.clone().unwrap_or_default();
            if g_retry.error {
                retry_reason = format!("{retry_reason}（二次重试前终端不可读：{}）", g_retry.error_display());
            }
            if !is_confirmed_idle_shell(&g_retry) {
                on_log("终端非空闲 shell，禁止重发启动命令", &retry_reason);
                bail = Some(
                    finalize_failed_surgery(
                        &FinalizeFailedParams {
                            root: Some(root.to_path_buf()),
                            role: role.to_string(),
                            hc_term: Some(term.to_string()),
                            reason: format!(
                                "status_not_ready：二次重试前终端非空闲 shell，禁止重发启动命令（{retry_reason}）"
                            ),
                            session_mutated: true,
                            release_keeps: Some(release_all_keeps.clone()),
                            ..Default::default()
                        },
                        deps,
                        Some(on_log),
                    )
                    .into(),
                );
            } else {
                let sent2 = launch_and_wait(deps, term, &launch_cmd, on_log);
                if sent2.status != 0 {
                    fg_ready = WaitForegroundOutcome {
                        ok: false,
                        stage: Some("fg_not_started".to_string()),
                        reason: Some(retry_reason),
                    };
                } else {
                    let fg_retry = wait_engine_foreground(deps, term, ctx.launch_engine);
                    if !fg_retry.ok && fg_retry.stage.as_deref() == Some("status_not_ready") {
                        on_log("新引擎前台未就绪", fg_retry.reason.as_deref().unwrap_or(""));
                        bail = Some(
                            finalize_failed_surgery(
                                &FinalizeFailedParams {
                                    root: Some(root.to_path_buf()),
                                    role: role.to_string(),
                                    hc_term: Some(term.to_string()),
                                    reason: fg_retry.reason.clone().unwrap_or_else(|| "status_not_ready".to_string()),
                                    session_mutated: true,
                                    release_keeps: Some(release_all_keeps.clone()),
                                    ..Default::default()
                                },
                                deps,
                                Some(on_log),
                            )
                            .into(),
                        );
                    } else {
                        fg_ready = fg_retry;
                    }
                }
            }
        }
        match bail {
            Some(outcome) => LaunchSection::Bail(outcome),
            None if fg_ready.ok => LaunchSection::Ready,
            None => LaunchSection::NotReady(fg_ready),
        }
    };
    restore_omp(&mut omp_snapshot, deps, on_log);
    let fg_ready = match section {
        LaunchSection::Ready => {
            WaitForegroundOutcome {
                ok: true,
                ..Default::default()
            }
        }
        LaunchSection::Bail(outcome) => return outcome,
        LaunchSection::NotReady(fg) => fg,
    };
    if !fg_ready.ok {
        let fg_reason = fg_ready.reason.clone().unwrap_or_else(|| "fg_not_started".to_string());
        if fg_ready.stage.as_deref() == Some("fg_not_started")
            && ctx.old_native_id.is_some_and(|s| !s.is_empty())
        {
            // Rollback branch (JS I-060): stop-back gate, isolated
            // script old-id writeback, then the rollback impl. The
            // Rust default impl is "not configured" (final assembly
            // injects the revive-backed rollback); it fails closed
            // into the blocked landing with `rolledBack:false`,
            // preserving every handoff document.
            let g_before_rb = deps.hc_get_obs(term);
            let mut stop_back_ok = true;
            let mut stop_back_reason = String::new();
            if !g_before_rb.error && !is_confirmed_idle_shell(&g_before_rb) {
                on_log(
                    "回滚前前台仍有非 shell 进程，先停旧退回空闲 shell",
                    &g_before_rb.fg_argv.chars().take(40).collect::<String>(),
                );
                let stop_back = match &deps.stop_engine {
                    Some(f) => f(term, g_before_rb.fg_pid),
                    None => stop_old_foreground(
                        deps,
                        term,
                        g_before_rb.fg_pid,
                        g_before_rb.pid,
                        on_log,
                        Some(g_before_rb.argv_text()),
                    ),
                };
                if !stop_back.ok {
                    stop_back_ok = false;
                    stop_back_reason = stop_back.reason.clone().unwrap_or_default();
                    on_log("回滚前停旧超时，放弃自动回滚", &stop_back_reason);
                } else {
                    if let Some(rel) = &stop_back.release_keep {
                        keep_releases.lock().expect("keep releases").push(rel.clone());
                    }
                    reset_shell_pty(g_before_rb.pid.unwrap_or(0), Some(deps));
                }
            }
            if !stop_back_ok {
                let outcome = finalize_failed_surgery(
                    &FinalizeFailedParams {
                        root: Some(root.to_path_buf()),
                        role: role.to_string(),
                        hc_term: Some(term.to_string()),
                        reason: format!("{fg_reason}；回滚前停旧失败：{stop_back_reason}"),
                        session_mutated: true,
                        release_keeps: Some(release_all_keeps.clone()),
                        extra: Some(serde_json::json!({ "rolledBack": false })),
                        ..Default::default()
                    },
                    deps,
                    Some(on_log),
                );
                return outcome.into();
            }
            if let Some(iso) = &iso1 {
                let launcher = resolve_pane_launcher_default(ctx.engine, deps);
                let rw_back = rewrite_run_session_script(
                    ctx.engine,
                    &iso.script_path,
                    ctx.old_native_id,
                    ctx.extra_args,
                    ctx.disable_native,
                    launcher.as_deref(),
                );
                if !rw_back.ok {
                    let rw_reason = rw_back.reason.clone().unwrap_or_else(|| "rewrite_failed".to_string());
                    on_log("回滚前隔离脚本写回旧会话 id 失败，放弃自动回滚", &rw_reason);
                    let outcome = finalize_failed_surgery(
                        &FinalizeFailedParams {
                            root: Some(root.to_path_buf()),
                            role: role.to_string(),
                            hc_term: Some(term.to_string()),
                            reason: format!("{fg_reason}；回滚前隔离脚本写回失败：{rw_reason}"),
                            session_mutated: true,
                            release_keeps: Some(release_all_keeps.clone()),
                            extra: Some(serde_json::json!({ "rolledBack": false })),
                            ..Default::default()
                        },
                        deps,
                        Some(on_log),
                    );
                    return outcome.into();
                }
                let old_short: String = ctx.old_native_id.unwrap_or("").chars().take(12).collect();
                on_log("回滚前隔离脚本已恢复旧会话 id", &format!("{} {old_short}…", ctx.engine));
            }
            let _ = lock::delete_rotate_lock(root, role);
            let _ = lock::set_hc_lifecycle_deps(deps, term, None);
            let req = RollbackReq {
                root: root.to_path_buf(),
                role: role.to_string(),
                term: term.to_string(),
                old_engine: ctx.engine.to_string(),
                old_native_id: ctx.old_native_id.map(str::to_string),
                target_engine: ctx.launch_engine.to_string(),
                reason: fg_reason.clone(),
            };
            let rb = match &deps.rollback_old_session {
                Some(f) => f(&req),
                // C1448 §4.1: no injected closure -> revive the old
                // session for real over the mandatory TerminalIo.
                None => rollback_via_heal_member(&req, &deps.terminal_io, &deps.env),
            };
            if rb.ok {
                on_log(
                    "新引擎拉起失败，已自动回滚复活原会话",
                    &format!(
                        "{role} 原引擎 {}（{}）",
                        ctx.engine,
                        fg_reason.chars().take(100).collect::<String>()
                    ),
                );
                if let Some(notify) = &deps.notify_rollback {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| notify(&req)));
                }
                release_all_keeps();
                clear_active_surgery_state(&root.to_string_lossy(), role);
                return ExecSurgeryOutcome {
                    ok: false,
                    exit_code: 7,
                    reason: Some(format!(
                        "{fg_reason}（已自动回滚复活原会话 {}）",
                        ctx.engine
                    )),
                    rolled_back: Some(true),
                    ..Default::default()
                };
            }
            let outcome = finalize_failed_surgery(
                &FinalizeFailedParams {
                    root: Some(root.to_path_buf()),
                    role: role.to_string(),
                    hc_term: Some(term.to_string()),
                    reason: format!(
                        "{fg_reason}；自动回滚亦失败：{}",
                        rb.reason.as_deref().unwrap_or("unknown")
                    ),
                    session_mutated: true,
                    release_keeps: Some(release_all_keeps.clone()),
                    extra: Some(serde_json::json!({ "rolledBack": false })),
                    ..Default::default()
                },
                deps,
                Some(on_log),
            );
            return outcome.into();
        }
        on_log("新引擎前台未就绪", &fg_reason);
        let outcome = finalize_failed_surgery(
            &FinalizeFailedParams {
                root: Some(root.to_path_buf()),
                role: role.to_string(),
                hc_term: Some(term.to_string()),
                reason: fg_reason,
                session_mutated: true,
                release_keeps: Some(release_all_keeps.clone()),
                ..Default::default()
            },
            deps,
            Some(on_log),
        );
        return outcome.into();
    }
    // Engine foreground ready.
    let g_after_launch = deps.hc_get_obs(term);
    {
        let mut patch = Map::new();
        patch.insert(
            "newPid".to_string(),
            g_after_launch.fg_pid.map(Value::from).unwrap_or(Value::Null),
        );
        patch.insert("heartbeatAt".to_string(), Value::from(deps.now_ms()));
        let _ = lock::write_rotate_lock(root, role, &Value::Object(patch));
    }
    let mut pre_captured_id: Option<String> = None;
    if ctx.launch_engine == "opencode" {
        let mut candidate: Option<String> = None;
        let from_argv = match &deps.extract_id_from_argv {
            Some(f) => f(ctx.launch_engine, &g_after_launch.fg_argv),
            None => extract_id_from_argv_default(ctx.launch_engine, &g_after_launch.fg_argv),
        };
        let excluded = |id: &str| {
            Some(id) == ctx.old_native_id
                || ctx
                    .pre_existing_ids
                    .is_some_and(|set| set.contains(id))
        };
        if let Some(id) = from_argv.filter(|id| !excluded(id)) {
            candidate = Some(id);
        } else if (g_after_launch.fg_pid.is_some() || g_after_launch.pid.is_some())
            && let Some(f) = &deps.lookup_native_id {
                let look = f(
                    ctx.launch_engine,
                    &LookupNativeIdCtx {
                        pid: g_after_launch.fg_pid,
                        fg_pid: g_after_launch.fg_pid,
                        term_pid: g_after_launch.pid,
                        cwd: g_after_launch.cwd.clone().map(PathBuf::from).or_else(|| ctx.g0.cwd.clone().map(PathBuf::from)),
                        fg_argv: g_after_launch.fg_argv.clone(),
                        ..Default::default()
                    },
                );
                if let Some(id) = look.native_id.filter(|id| {
                    !id.is_empty() && id != "?" && id != "—" && !excluded(id)
                }) {
                    candidate = Some(id);
                }
            }
        if let Some(id) = candidate {
            let mut patch = Map::new();
            patch.insert("newNativeId".to_string(), Value::String(id.clone()));
            patch.insert("heartbeatAt".to_string(), Value::from(deps.now_ms()));
            let _ = lock::write_rotate_lock(root, role, &Value::Object(patch));
            if ctx.cross_engine {
                let _ = update_roster_engine_and_native_id(root, role, ctx.launch_engine, &id, on_log);
            } else {
                let _ = update_roster_native_id(root, role, &id, on_log);
            }
            pre_captured_id = Some(id);
        }
    }
    let rotate_fresh_pre_captured: Option<String> = if ctx.launch_engine == "opencode" {
        pre_captured_id.clone().filter(|id| {
            ctx.pre_existing_ids
                .is_some_and(|set| !set.contains(id))
        })
    } else {
        None
    };
    let sync_engine_on_exit7 = |root: &Path, role: &str, deps: &RotateDeps, pre_captured: &Option<String>, on_log: &LogFn| {
        let _ = (root, role, deps, pre_captured, on_log);
    };
    let _ = &sync_engine_on_exit7;
    // C1694: new session is foreground-ready; release surgery PTY lock before
    // first-sentence delivery (`.rotate.lock` + `rotating` still hold normal
    // mail and block watchdog offline revive).
    ctx.surgery_terminal_guard.release();
    let first_verify = deliver_and_verify_first_sentence(
        root,
        role,
        ctx.first_sentence,
        term,
        ctx.launch_engine,
        ctx.switch_start_ms,
        rotate_fresh_pre_captured.as_deref().or(pre_captured_id.as_deref()),
        ctx.rotate_id,
        deps,
        on_log,
        ctx.detached_worker,
    );
    if !first_verify.ok {
        sync_engine_on_exit7_fn(&ctx, &pre_captured_id, on_log);
        let outcome = finalize_failed_surgery(
            &FinalizeFailedParams {
                root: Some(root.to_path_buf()),
                role: role.to_string(),
                hc_term: Some(term.to_string()),
                reason: first_verify.reason.clone().unwrap_or_else(|| "first_sentence_undelivered".to_string()),
                session_mutated: true,
                release_keeps: Some(release_all_keeps.clone()),
                ..Default::default()
            },
            deps,
            Some(on_log),
        );
        return outcome.into();
    }
    let captured = match &pre_captured_id {
        Some(id) => CaptureOutcome {
            ok: true,
            id: Some(id.clone()),
            reason: None,
        },
        None => capture_new_native_id(
            deps,
            term,
            ctx.launch_engine,
            ctx.old_native_id,
            ctx.g0.cwd.as_deref().map(Path::new).unwrap_or(root),
            on_log,
            ctx.pre_existing_ids,
        ),
    };
    if !captured.ok {
        let reason = format!(
            "capture_timeout_after_first_sentence：{}；{}",
            captured.reason.as_deref().unwrap_or("unknown"),
            adopt_hint(role)
        );
        on_log("新原生 ID 捕获失败", &reason);
        sync_engine_on_exit7_fn(&ctx, &pre_captured_id, on_log);
        let outcome = finalize_failed_surgery(
            &FinalizeFailedParams {
                root: Some(root.to_path_buf()),
                role: role.to_string(),
                hc_term: Some(term.to_string()),
                reason,
                session_mutated: true,
                release_keeps: Some(release_all_keeps.clone()),
                ..Default::default()
            },
            deps,
            Some(on_log),
        );
        return outcome.into();
    }
    let new_id = captured.id.clone().unwrap_or_default();
    if first_verify.completed_by_signal {
        // C1475 §3.1: the signal-completed shortcut skips
        // `finalize_captured_session`, so its roster writeback is
        // the only one — a failure here must land blocked, never
        // be swallowed under a success outcome.
        let roster_ok = if ctx.cross_engine {
            update_roster_engine_and_native_id(root, role, ctx.launch_engine, &new_id, on_log)
        } else {
            update_roster_native_id(root, role, &new_id, on_log)
        };
        if !roster_ok {
            let outcome = finalize_failed_surgery(
                &FinalizeFailedParams {
                    root: Some(root.to_path_buf()),
                    role: role.to_string(),
                    hc_term: Some(term.to_string()),
                    reason: format!(
                        "roster_new_native_id_writeback_failed: {new_id}；{}",
                        adopt_hint(role)
                    ),
                    session_mutated: true,
                    release_keeps: Some(release_all_keeps.clone()),
                    ..Default::default()
                },
                deps,
                Some(on_log),
            );
            return outcome.into();
        }
        record_seat_runtime_best_effort(root, deps, on_log, "起新就绪后");
        release_all_keeps();
        clear_active_surgery_state(&root.to_string_lossy(), role);
        return ExecSurgeryOutcome {
            ok: true,
            exit_code: 0,
            new_native_id: Some(new_id),
            ..Default::default()
        };
    }
    let _ = lock::reset_seat_notifications_on_session_change(
        root,
        role,
        ctx.prior_native_id,
        Some(&new_id),
        ctx.switch_start_ms,
    );
    let finalized = finalize_captured_session(
        &FinalizeCapturedParams {
            root: root.to_path_buf(),
            role: role.to_string(),
            term: term.to_string(),
            engine: ctx.engine.to_string(),
            launch_engine: ctx.launch_engine.to_string(),
            cross_engine: ctx.cross_engine,
            explicit_agent_choice: ctx.explicit_agent_choice,
            iso1: iso1.clone(),
            extra_args: ctx.extra_args.to_vec(),
            handoff_dir: ctx.handoff_dir.to_path_buf(),
            old_id8: ctx.old_id8.to_string(),
            new_id: new_id.clone(),
            disable_native: ctx.disable_native,
            profile_resolved: ctx.resolved_profile.cloned(),
            profile_id: if ctx.target_profile_id.is_empty() {
                None
            } else {
                Some(ctx.target_profile_id.to_string())
            },
        },
        deps,
        on_log,
    );
    if finalized.ok { record_seat_runtime_best_effort(root, deps, on_log, "起新就绪后"); }
    release_all_keeps();
    clear_active_surgery_state(&root.to_string_lossy(), role);
    let _ = ctx.stamp;
    ExecSurgeryOutcome {
        ok: finalized.ok,
        exit_code: finalized.exit_code,
        reason: finalized.reason.clone(),
        blocked: if finalized.ok { None } else { Some(true) },
        new_native_id: finalized.new_native_id,
        ..Default::default()
    }
}

fn sync_engine_on_exit7_fn(ctx: &StopRelaunchCtx, pre_captured: &Option<String>, on_log: &LogFn) {
    if !ctx.cross_engine {
        return;
    }
    let mut patch = codinghub_project::roster::RosterMemberPatch {
        engine: Some(ctx.launch_engine.to_string()),
        ..Default::default()
    };
    if let Some(id) = pre_captured {
        patch.native_id = Some(id.clone());
    }
    let log = on_log.clone();
    let _ = codinghub_project::roster::update_roster_member(
        ctx.root,
        ctx.role,
        &patch,
        move |name: &str, detail: &str| log(name, detail),
    );
    on_log(
        &format!("{} 异常退场同步 roster 引擎", ctx.role),
        &format!(
            "{} → {}（防 agent_mismatch -> no_route）",
            ctx.engine, ctx.launch_engine
        ),
    );
}








pub(crate) const FOLDED_DRAFT_MARKERS: [&str; 5] = [
    "[Pasted text #",
    "[Pasted Content ",
    "[paste #",
    "[Image #",
    "[...Truncated text #",
];

pub(crate) fn is_folded_draft_text(text: &str) -> bool {
    FOLDED_DRAFT_MARKERS.iter().any(|m| text.contains(m))
}

pub(crate) fn format_folded_draft_message(seat: &str, term: &str) -> String {
    format!("✗ 无法换会话：{seat}（终端 {term}）当前空闲输入框内有折叠的大段粘贴或图片，程序读不到原文，已停手保留原内容（未发中断）。请先去终端 {term} 发送或按 Ctrl+U 清空框内内容，处理完后重新执行：codinghub rotate {seat} --force\nCannot rotate session: {seat} (terminal {term}) has a folded large paste or image in the idle input box, and the original content cannot be read. Stopped without interrupting or modifying the input. Send or press Ctrl+U to clear it in terminal {term} first, then re-run: codinghub rotate {seat} --force")
}

pub(crate) fn check_force_folded_draft_precheck(
    deps: &RotateDeps,
    seat: &str,
    term: &str,
    engine: &str,
    obs: &RotateTermObs,
    old_session_error: bool,
) -> Result<(), RotateCliError> {
    if old_session_error || obs.state.as_deref() != Some("live") || !matches!(obs.status_state().as_deref(), Some("idle" | "done")) {
        return Ok(());
    }
    let (full, pair) = super::blue_green::read_screen_and_pair(deps, term, engine);
    if pair.error.is_none() && !super::blue_green::is_blocking_modal_screen(&full) && pair.rec.state == "draft" && is_folded_draft_text(&pair.rec.draft_text) {
        return Err(fail_cli_code(6, "folded_draft_unrecoverable", format_folded_draft_message(seat, term)));
    }
    Ok(())
}

#[cfg(test)]
mod s4_tests {
    use super::*;
    use crate::traits::{
        MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
        TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
    };

    struct S4Io;
    impl TerminalIo for S4Io {
        fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, codinghub_rpc_types::CoreRpcError> { Ok(vec![]) }
        fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, codinghub_rpc_types::CoreRpcError> { Ok(None) }
        fn read_terminal(&self, _: &str) -> Result<String, codinghub_rpc_types::CoreRpcError> { Ok(String::new()) }
        fn write_terminal(&self, _: &str, _: &str) -> Result<(), codinghub_rpc_types::CoreRpcError> { Ok(()) }
        fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, codinghub_rpc_types::CoreRpcError> { Ok(Default::default()) }
        fn stop_terminal(&self, _: &str) -> Result<(), codinghub_rpc_types::CoreRpcError> { Ok(()) }
    }

    struct S4Mail;
    impl MailSender for S4Mail {
        fn send_mail(&self, _: &OutboundMailRequest) -> Result<OutboundMailResult, crate::traits::MailSendError> { Ok(OutboundMailResult { mail_id: "m".into() }) }
        fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, crate::traits::MailSendError> { Ok(Default::default()) }
        fn kick_mail(&self, _: &Path, _: &str) -> Result<(), crate::traits::MailSendError> { Ok(()) }
    }

    #[test]
    fn s4_rotate_strips_subagent_model_env_vars() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().to_string());
        env.insert("CLAUDE_CODE_SUBAGENT_MODEL".to_string(), "old".to_string());
        env.insert("CLAUDE_CODE_SUBAGENT_MODEL_HAIKU".to_string(), "small".to_string());
        let out = build_relaunch_command(&BuildRelaunchParams {
            engine: "claude".into(), launch_engine: Some("claude".into()),
            fg_argv: "claude --model old".into(), full_access: false,
            host_home: Some(home), env, ..Default::default()
        });
        assert!(out.ok, "reason={:?}", out.reason);
        let cmd = out.cmd.unwrap();
        assert!(!cmd.contains("CLAUDE_CODE_SUBAGENT_MODEL="));
        assert!(cmd.contains("-u CLAUDE_CODE_SUBAGENT_MODEL"));
        assert!(cmd.contains("-u CLAUDE_CODE_SUBAGENT_MODEL_HAIKU"));
    }

    #[test]
    fn s4_rotate_key_node_records_seat_runtime_best_effort() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(root.join("ledger/roster.md"), "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sid-rot1 | — | — | local | 在岗 | |\n").unwrap();
        let mut deps = RotateDeps::new(Arc::new(S4Io), Arc::new(S4Mail));
        deps.env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        deps.env.insert("HOME".to_string(), home.to_string_lossy().to_string());
        deps.hc_get = Some(Arc::new(|_| RotateTermObs {
            error: false, state: Some("live".into()), fg_argv: "claude".into(), ..Default::default()
        }));
        deps.hc_read = Some(Arc::new(|_| String::new()));
        let logs: LogFn = Arc::new(|_, _| {});
        record_seat_runtime_best_effort(&root, &deps, &logs, "停旧前");
        let members = crate::seat_runtime::read_seat_runtime_members(&root);
        assert_eq!(members.get("leader").and_then(|m| crate::seat_runtime::member_scalar(&m.native_id)), Some("sid-rot1"));
        // best-effort: missing roster must not panic or fail the surgery
        let missing = tmp.path().join("missing");
        record_seat_runtime_best_effort(&missing, &deps, &logs, "起新就绪后");
    }
}
