//! `m1d`: 1:1 port of `scripts/mail/channels/opencode-plugin.mjs`.
//!
//! JS exports mirrored:
//! - `meta` → [`OpencodePluginChannel::meta`] + [`param_specs`]
//! - `validateParams` → [`OpencodePluginParams::from_params`]
//! - `safePluginName` → [`safe_plugin_name`]
//! - `resolvePluginDir` → [`resolve_plugin_dir`]
//! - `statePaths` → [`state_paths`] / [`OpencodePluginPaths`]
//! - `resolveState` → [`resolve_state`]
//! - `probe` / `deliver` / `inject` → `MailChannel` methods (JS has no `idle`)
//!
//! Protocol: the opencode v2 project plugin (`assets/opencode-plugin-index.ts`)
//! polls `spool.jsonl` and calls `ctx.session.prompt({sessionID, text})` for
//! the *line-carried* sessionId (never a `session.list` first-element
//! fallback). This channel appends `{id, sessionId, text, model?}` and waits
//! for `{ev:"prompted", admitted}` in `ack.jsonl`.
//!
//! `C1430` / legacy `unknown` no-ack rule (contract erratum 22): on ack
//! timeout the spool entry is left in place, ack is re-checked once, and the
//! outcome is `uncertain` (`unknown`). Dispatcher waits full `ackTimeoutMs`,
//! then falls through while holding the lock.

use crate::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelParamSpec, ChannelProbe, MailChannel,
    ParamType,
};
use crate::channels::watch::{
    ParamDef, ParamKind, absolutize, append_private_line, asset_readable, ensure_private_dir,
    env_of, gen_unique_id, json_i64, json_id, json_str, letter_id_of, param_bool, param_string,
    param_u64, payload_kind, project_root_of, read_json_lines, read_json_object,
    resolve_asset_path, safe_seat_key, seat_key_for_inject, seat_key_of, sleep_ms,
    validate_params_strict,
};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const JS_SOURCE: &str = "scripts/mail/channels/opencode-plugin.mjs";
pub const ASSET_NAME: &str = "opencode-plugin-index.ts";

pub const PARAM_DEFS: &[ParamDef] = &[
    ParamDef {
        key: "enabled",
        kind: ParamKind::Bool,
    },
    ParamDef {
        key: "ackTimeoutMs",
        kind: ParamKind::Num {
            min: 200.0,
            max: 30000.0,
        },
    },
    ParamDef {
        key: "visibleTimeoutMs",
        kind: ParamKind::Num {
            min: 500.0,
            max: 60000.0,
        },
    },
    ParamDef {
        key: "pollMs",
        kind: ParamKind::Num {
            min: 50.0,
            max: 5000.0,
        },
    },
    ParamDef {
        key: "pluginName",
        kind: ParamKind::Str,
    },
    ParamDef {
        key: "spoolDir",
        kind: ParamKind::Str,
    },
];
pub const CONTROL_PARAM_KEYS: &[&str] = &["support", "seatKey", "projectRoot", "assetPath"];
pub const LAUNCH_PATHS: &[&str] = &["panel", "revive", "rotate"];

/// JS `meta.params` as typed specs.
pub fn param_specs() -> Vec<(&'static str, ChannelParamSpec)> {
    let num = |min: f64, max: f64, default: f64| ChannelParamSpec {
        param_type: ParamType::Number,
        min: Some(min),
        max: Some(max),
        allowed_values: Vec::new(),
        default: json!(default),
    };
    let s = |default: &str| ChannelParamSpec {
        param_type: ParamType::String,
        min: None,
        max: None,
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
        ("ackTimeoutMs", num(200.0, 30000.0, 2000.0)),
        ("visibleTimeoutMs", num(500.0, 60000.0, 5000.0)),
        ("pollMs", num(50.0, 5000.0, 300.0)),
        ("pluginName", s("codinghub-mail")),
        ("spoolDir", s("")),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpencodePluginParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub poll_ms: u64,
    pub plugin_name: String,
    pub spool_dir: String,
    pub asset_path: Option<String>,
    pub seat_key: Option<String>,
    pub project_root: Option<String>,
    pub support: Option<String>,
}

impl OpencodePluginParams {
    pub fn from_params(params: &Map<String, Value>) -> Result<Self, String> {
        validate_params_strict(params, PARAM_DEFS, CONTROL_PARAM_KEYS)?;
        Ok(Self {
            enabled: param_bool(params, "enabled", true),
            ack_timeout_ms: param_u64(params, "ackTimeoutMs", 2000),
            visible_timeout_ms: param_u64(params, "visibleTimeoutMs", 5000),
            poll_ms: param_u64(params, "pollMs", 300),
            plugin_name: param_string(params, "pluginName", "codinghub-mail"),
            spool_dir: param_string(params, "spoolDir", ""),
            asset_path: crate::channels::watch::control_str(params, "assetPath"),
            seat_key: crate::channels::watch::control_str(params, "seatKey"),
            project_root: crate::channels::watch::control_str(params, "projectRoot"),
            support: crate::channels::watch::control_str(params, "support"),
        })
    }
}

/// JS `safePluginName`: invalid runs → `-`, leading dots → `-`, dot runs → `-`;
/// empty → `"codinghub-mail"`. Single-segment only (no path traversal).
pub fn safe_plugin_name(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_bad_run = false;
    for ch in value.trim().chars() {
        let ok = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        if ok {
            out.push(ch);
            in_bad_run = false;
        } else if !in_bad_run {
            out.push('-');
            in_bad_run = true;
        }
    }
    let mut cleaned = String::with_capacity(out.len());
    let chars: Vec<char> = out.chars().collect();
    let mut i = 0;
    // leading dots → '-'
    if !chars.is_empty() && chars[0] == '.' {
        cleaned.push('-');
        while i < chars.len() && chars[i] == '.' {
            i += 1;
        }
    }
    while i < chars.len() {
        if chars[i] == '.' {
            let mut j = i;
            while j < chars.len() && chars[j] == '.' {
                j += 1;
            }
            if j - i >= 2 {
                cleaned.push('-');
            } else {
                cleaned.push('.');
            }
            i = j;
        } else {
            cleaned.push(chars[i]);
            i += 1;
        }
    }
    if cleaned.is_empty() {
        "codinghub-mail".to_string()
    } else {
        cleaned
    }
}

/// JS `normalizeModel`: accepts `{providerID, modelID}` or `"provider/model"`;
/// anything else → None (spool line omits `model`; plugin uses session default).
pub fn normalize_model(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    match value {
        Value::String(s) => {
            let text = s.trim();
            let slash = text.find('/')?;
            if slash == 0 || slash >= text.len().saturating_sub(1) {
                return None;
            }
            let provider = text[..slash].trim();
            let model = text[slash + 1..].trim();
            if provider.is_empty() || model.is_empty() {
                None
            } else {
                Some(json!({"providerID": provider, "modelID": model}))
            }
        }
        Value::Object(_) => {
            let provider = json_str(value, "providerID").unwrap_or("").trim();
            let model = json_str(value, "modelID").unwrap_or("").trim();
            if provider.is_empty() || model.is_empty() {
                None
            } else {
                Some(json!({"providerID": provider, "modelID": model}))
            }
        }
        _ => None,
    }
}

fn valid_fresh_pre_captured_id(value: Option<&str>) -> Option<String> {
    let t = value?.trim();
    if t.is_empty() || t == "?" || t == "—" {
        None
    } else {
        Some(t.to_string())
    }
}

/// JS `statePaths(dir)`.
#[derive(Debug, Clone, PartialEq)]
pub struct OpencodePluginPaths {
    pub dir: PathBuf,
    pub state_path: PathBuf,
    pub spool_path: PathBuf,
    pub ack_path: PathBuf,
}

pub fn state_paths(dir: &Path) -> OpencodePluginPaths {
    OpencodePluginPaths {
        dir: dir.to_path_buf(),
        state_path: dir.join("plugin.state.json"),
        spool_path: dir.join("spool.jsonl"),
        ack_path: dir.join("ack.jsonl"),
    }
}

/// JS `resolvePluginDir`.
pub fn resolve_plugin_dir(
    explicit_dir: &str,
    project_root: Option<&Path>,
    seat_key: &str,
    xdg_runtime_dir: Option<&str>,
) -> PathBuf {
    let t = explicit_dir.trim();
    if !t.is_empty() {
        return absolutize(Path::new(t));
    }
    if let Some(pr) = project_root {
        return pr.join("work/runtime/mail-opencode-plugin").join(seat_key);
    }
    if let Some(xdg) = xdg_runtime_dir
        && !xdg.trim().is_empty()
    {
        return Path::new(xdg.trim())
            .join("codinghub-opencode-plugin")
            .join(seat_key);
    }
    std::env::temp_dir()
        .join(format!(
            "codinghub-opencode-plugin-{}",
            crate::channels::watch::current_uid()
        ))
        .join(seat_key)
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpencodePluginState {
    pub seat_key: String,
    pub plugin_name: String,
    pub paths: OpencodePluginPaths,
}

/// JS `resolveState(ctx, member, params)`.
pub fn resolve_state(
    ctx: &ChannelContext,
    params: &Map<String, Value>,
) -> Result<OpencodePluginState, String> {
    let p = OpencodePluginParams::from_params(params)?;
    let seat_key = match &p.seat_key {
        Some(s) => safe_seat_key(s),
        None => seat_key_of(ctx, params)?,
    };
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_plugin_dir(&p.spool_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    Ok(OpencodePluginState {
        seat_key,
        plugin_name: safe_plugin_name(&p.plugin_name),
        paths: state_paths(&dir),
    })
}

/// Workdir (`C1436` #4): `ctx.cwd`, else the project root, always
/// converted to an absolute path. The legacy `extra.directory` /
/// `extra.workdir` snapshot bags are never consulted.
fn workdir_of(ctx: &ChannelContext) -> Option<PathBuf> {
    if let Some(cwd) = &ctx.cwd
        && !cwd.as_os_str().is_empty()
    {
        return Some(absolutize(cwd));
    }
    project_root_of(ctx, &ctx.params).map(|root| absolutize(&root))
}

fn deployed_path_for(workdir: Option<&Path>, plugin_name: &str) -> Option<PathBuf> {
    let wd = workdir?;
    Some(
        wd.join(".opencode/plugins")
            .join(safe_plugin_name(plugin_name))
            .join("index.ts"),
    )
}

/// JS `sessionIdOf(member)`: reads ONLY explicit `ctx.native_id` (`C1455` #4).
fn session_id_of(ctx: &ChannelContext) -> Option<String> {
    ctx.native_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

type PidAliveFn = std::sync::Arc<dyn Fn(i64) -> bool + Send + Sync>;

#[derive(Debug, Clone)]
struct LoadedAssessment {
    loaded: bool,
    pid: Option<i64>,
    state: Option<Value>,
}

/// opencode-plugin channel (`scripts/mail/channels/opencode-plugin.mjs`).
pub struct OpencodePluginChannel {
    pid_alive: PidAliveFn,
}

impl Default for OpencodePluginChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl OpencodePluginChannel {
    pub fn new() -> Self {
        Self {
            pid_alive: std::sync::Arc::new(crate::channels::watch::pid_alive_default),
        }
    }

    /// Test / host injection for pid-liveness (JS `ctx.isPidAlive`).
    pub fn with_hooks(pid_alive: PidAliveFn) -> Self {
        Self { pid_alive }
    }

    fn is_pid_alive(&self, pid: i64) -> bool {
        pid > 0 && (self.pid_alive)(pid)
    }

    fn assess_loaded(&self, paths: &OpencodePluginPaths) -> LoadedAssessment {
        let state = read_json_object(&paths.state_path);
        let pid = state
            .as_ref()
            .and_then(|s| json_i64(s, "pid"))
            .filter(|v| *v > 0);
        let pid = match pid {
            Some(p) => p,
            None => {
                return LoadedAssessment {
                    loaded: false,
                    pid: None,
                    state: None,
                };
            }
        };
        if !self.is_pid_alive(pid) {
            return LoadedAssessment {
                loaded: false,
                pid: Some(pid),
                state,
            };
        }
        LoadedAssessment {
            loaded: true,
            pid: Some(pid),
            state,
        }
    }

    /// JS `findAck`: only delivery receipts (`ev` absent or `prompted`);
    /// late-error diagnostics never decide the outcome.
    fn find_ack(&self, paths: &OpencodePluginPaths, id: &str) -> Option<Value> {
        for rec in read_json_lines(&paths.ack_path) {
            match rec.get("ev") {
                None => {}
                Some(v) => {
                    if v.as_str() != Some("prompted") {
                        continue;
                    }
                }
            }
            if json_id(&rec).as_deref() == Some(id) {
                return Some(rec);
            }
        }
        None
    }

    /// JS fallback when roster has no sessionId: unique live session in the
    /// target directory from `plugin.state.json.sessions`. Err(reason) mirrors
    /// the JS rejected outcomes (`multiple_live_sessions_in_dir` /
    /// `missing_session_id`); Ok(None) = cannot decide here (caller rejects).
    fn fallback_unique_live_session(
        &self,
        ctx: &ChannelContext,
        state: Option<&Value>,
    ) -> Result<Option<String>, String> {
        // C1436 #4: query the plugin's live session state for the target
        // workdir directly — never the stale `extra.liveSessions` roster
        // snapshot. Sessions are filtered to the target workdir below.
        let sessions = state
            .and_then(|s| s.get("sessions"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target_dir = workdir_of(ctx).map(|p| p.display().to_string());
        let norm = |d: &str| d.trim_end_matches('/').to_string();
        let mut ids: Vec<String> = Vec::new();
        for s in &sessions {
            if s.get("archived") == Some(&Value::Bool(true)) {
                continue;
            }
            if s.get("alive") == Some(&Value::Bool(false)) {
                continue;
            }
            if let (Some(want), Some(have)) = (&target_dir, json_str(s, "directory"))
                && !have.is_empty()
                && norm(have) != norm(want)
            {
                continue;
            }
            let id = json_str(s, "id")
                .or_else(|| json_str(s, "sessionId"))
                .unwrap_or("")
                .trim()
                .to_string();
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        unique_or_err(ids)
    }
}

fn unique_or_err(mut ids: Vec<String>) -> Result<Option<String>, String> {
    ids.sort();
    ids.dedup();
    match ids.len() {
        0 => Ok(None),
        1 => Ok(Some(ids.into_iter().next().unwrap())),
        n => Err(format!("multiple_live_sessions_in_dir:{n}")),
    }
}

impl MailChannel for OpencodePluginChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "opencode-plugin",
            needs: &[],
        }
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        OpencodePluginParams::from_params(params).map(|_| ())
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match OpencodePluginParams::from_params(&ctx.params) {
            Ok(p) => p,
            Err(e) => {
                return ChannelProbe {
                    available: false,
                    reason: Some("invalid_params".to_string()),
                    details: Some(json!({"errors": e})),
                };
            }
        };
        if !p.enabled {
            return ChannelProbe::unavailable("disabled");
        }
        let asset_path = resolve_asset_path(ctx, &ctx.params, ASSET_NAME);
        if !asset_readable(&asset_path) {
            return ChannelProbe {
                available: false,
                reason: Some("plugin_asset_missing".to_string()),
                details: Some(json!({"assetPath": asset_path.display().to_string()})),
            };
        }
        let st = match resolve_state(ctx, &ctx.params) {
            Ok(s) => s,
            Err(e) if e == "missing_seat_key" => {
                return ChannelProbe {
                    available: false,
                    reason: Some("missing_seat_key".to_string()),
                    details: Some(json!({"errors": e})),
                };
            }
            Err(e) => {
                return ChannelProbe {
                    available: false,
                    reason: Some("invalid_params".to_string()),
                    details: Some(json!({"errors": e})),
                };
            }
        };
        let a = self.assess_loaded(&st.paths);
        if !a.loaded {
            return ChannelProbe {
                available: false,
                reason: Some("plugin_not_loaded".to_string()),
                details: Some(json!({
                    "pid": a.pid,
                    "pluginDir": st.paths.dir.display().to_string(),
                    "assetPath": asset_path.display().to_string(),
                })),
            };
        }
        let deployed = deployed_path_for(workdir_of(ctx).as_deref(), &p.plugin_name);
        let deployed_ok = deployed
            .as_ref()
            .map(|d| asset_readable(d))
            .unwrap_or(false);
        if !deployed_ok {
            return ChannelProbe {
                available: false,
                reason: Some("plugin_not_deployed".to_string()),
                details: Some(json!({
                    "pid": a.pid,
                    "pluginDir": st.paths.dir.display().to_string(),
                    "deployedPath": deployed.map(|d| d.display().to_string()),
                })),
            };
        }
        let version = a.state.as_ref().and_then(|s| s.get("version")).cloned();
        let loaded_at = a.state.as_ref().and_then(|s| s.get("loadedAt")).cloned();
        ChannelProbe {
            available: true,
            reason: None,
            details: Some(json!({
                "pid": a.pid,
                "version": version,
                "loadedAt": loaded_at,
                "pluginDir": st.paths.dir.display().to_string(),
                "deployedPath": deployed.map(|d| d.display().to_string()),
            })),
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        let fail = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "opencode-plugin".to_string(),
            delivered: false,
            uncertain: false,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };
        let uncertain = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "opencode-plugin".to_string(),
            delivered: false,
            uncertain: true,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };

        let kind = payload_kind(ctx);
        if kind == "raw-command" {
            return fail("raw_command_unsupported", None);
        }
        if kind != "mail-notify" {
            return fail(&format!("unsupported_payload_kind:{kind}"), None);
        }
        // JS order: rotate-first guard runs before param validation.
        let rotate_first = ctx.is_rotate_first_sentence;
        let fresh_id = if rotate_first {
            valid_fresh_pre_captured_id(ctx.fresh_pre_captured_id.as_deref())
        } else {
            None
        };
        if rotate_first && fresh_id.is_none() {
            return fail("rotate_first_sentence_missing_fresh_id", None);
        }
        let p = match OpencodePluginParams::from_params(&ctx.params) {
            Ok(p) => p,
            Err(e) => return fail("invalid_params", Some(json!({"errors": e}))),
        };
        if !p.enabled {
            return fail("disabled", None);
        }
        if ctx.payload.is_empty() {
            return fail("empty_text", None);
        }
        let st = match resolve_state(ctx, &ctx.params) {
            Ok(s) => s,
            Err(e) if e == "missing_seat_key" => {
                return fail("missing_seat_key", Some(json!({"error": e})));
            }
            Err(e) => return fail("plugin_dir_unavailable", Some(json!({"error": e}))),
        };
        let paths = &st.paths;
        if let Err(e) = ensure_private_dir(&paths.dir) {
            return fail(
                "plugin_dir_unavailable",
                Some(json!({"error": e.to_string()})),
            );
        }
        let assessment = self.assess_loaded(paths);
        if !assessment.loaded {
            return fail(
                "plugin_not_loaded",
                Some(json!({"pluginDir": paths.dir.display().to_string()})),
            );
        }

        let session_id = match fresh_id.clone().or_else(|| session_id_of(ctx)) {
            Some(s) => s,
            None => match self.fallback_unique_live_session(ctx, assessment.state.as_ref()) {
                Ok(Some(s)) => s,
                Ok(None) => return fail("missing_session_id", None),
                Err(multi) => {
                    let count = multi.rsplit(':').next().unwrap_or("").to_string();
                    let directory = workdir_of(ctx).map(|d| d.display().to_string());
                    return fail(
                        "multiple_live_sessions_in_dir",
                        Some(json!({"count": count, "directory": directory})),
                    );
                }
            },
        };

        // C1436 #3: trimmed `letter_id` only; absent/empty ⇒ fresh random
        // id — never `notification_id` / `mail_ids[0]`.
        let id = letter_id_of(ctx).unwrap_or_else(gen_unique_id);
        let mut entry = json!({"id": id, "sessionId": session_id, "text": ctx.payload});
        // C1436 #5: model comes from the explicit `ctx.model` field, never
        // the legacy `extra.model` bag.
        let model_value = ctx.model.as_ref().map(|m| Value::String(m.clone()));
        if let Some(model) = normalize_model(model_value.as_ref()) {
            entry["model"] = model;
        }
        let line = format!("{entry}\n");
        if ctx.is_cancelled() {
            return fail("cancelled", None);
        }
        if let Err(e) = append_private_line(&paths.spool_path, &line) {
            // C1436 #6 / legacy JS: spool write failure is a definite
            // rejection (`spool_unavailable`), never `uncertain`.
            return fail(
                "spool_unavailable",
                Some(json!({"error": e.to_string(), "id": id})),
            );
        }
        // C1436 #6: the ack deadline starts only after the write completes.
        let started = Instant::now();

        let deadline = started + Duration::from_millis(p.ack_timeout_ms);
        loop {
            if let Some(ack) = self.find_ack(paths, &id) {
                if ack.get("admitted") == Some(&Value::Bool(true)) {
                    let sid = json_str(&ack, "sessionId")
                        .map(str::to_string)
                        .unwrap_or_else(|| session_id.clone());
                    let ack_ms = started.elapsed().as_millis() as i64;
                    return ChannelOutcome::delivered(
                        "opencode-plugin",
                        Some(json!({"id": id, "sessionId": sid, "ackMs": ack_ms})),
                    );
                }
                if ack.get("admitted") == Some(&Value::Bool(false)) || ack.get("err").is_some() {
                    let reason = json_str(&ack, "err")
                        .map(str::to_string)
                        .unwrap_or_else(|| "prompt_rejected".to_string());
                    let sid = json_str(&ack, "sessionId")
                        .map(str::to_string)
                        .unwrap_or_else(|| session_id.clone());
                    return fail(&reason, Some(json!({"id": id, "sessionId": sid})));
                }
            }
            if ctx.is_cancelled() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).as_millis() as u64;
            sleep_ms(p.poll_ms.min(remaining).max(1));
        }

        if let Some(ack) = self.find_ack(paths, &id) {
            if ack.get("admitted") == Some(&Value::Bool(true)) {
                let sid = json_str(&ack, "sessionId")
                    .map(str::to_string)
                    .unwrap_or_else(|| session_id.clone());
                let ack_ms = started.elapsed().as_millis() as i64;
                return ChannelOutcome::delivered(
                    "opencode-plugin",
                    Some(json!({"id": id, "sessionId": sid, "ackMs": ack_ms})),
                );
            }
            if ack.get("admitted") == Some(&Value::Bool(false)) || ack.get("err").is_some() {
                let reason = json_str(&ack, "err")
                    .map(str::to_string)
                    .unwrap_or_else(|| "prompt_rejected".to_string());
                let sid = json_str(&ack, "sessionId")
                    .map(str::to_string)
                    .unwrap_or_else(|| session_id.clone());
                return fail(&reason, Some(json!({"id": id, "sessionId": sid})));
            }
        }
        // C1430 / legacy dispatch.mjs:833-899: return `unknown` (`uncertain=true`) without retracting.
        uncertain(
            "ack_timeout",
            Some(json!({"id": id, "spoolPath": paths.spool_path.display().to_string()})),
        )
    }

    // JS exports no `idle` for this channel: trait default (`None`) applies.

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let launch = ctx
            .launch_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "missing_launch_path".to_string())?;
        inject_for(ctx.seat.as_deref(), launch, &ctx.params, ctx).map(Some)
    }
}

/// JS `inject(engine, launchPath, params)`: env + deploy the v2 plugin body
/// to `.opencode/plugins/<name>/index.ts` (mode 0644 via the returned file spec).
pub fn inject_for(
    engine_seat: Option<&str>,
    launch_path: &str,
    params: &Map<String, Value>,
    ctx: &ChannelContext,
) -> Result<Value, String> {
    if !LAUNCH_PATHS.contains(&launch_path) {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = OpencodePluginParams::from_params(params)?;
    let seat_key = seat_key_for_inject(engine_seat, ctx, params, p.seat_key.clone())?;
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_plugin_dir(&p.spool_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let asset_path = resolve_asset_path(ctx, params, ASSET_NAME);
    if !asset_readable(&asset_path) {
        return Err("plugin_asset_missing".to_string());
    }
    let source =
        std::fs::read_to_string(&asset_path).map_err(|e| format!("plugin_asset_missing: {e}"))?;
    let plugin_name = safe_plugin_name(&p.plugin_name);
    Ok(json!({
        "argv": [],
        "env": {
            "CODINGHUB_OPENCODE_PLUGIN_DIR": dir.display().to_string(),
            "CODINGHUB_OPENCODE_PLUGIN_POLL_MS": p.poll_ms.to_string(),
        },
        "files": [{
            "path": format!(".opencode/plugins/{plugin_name}/index.ts"),
            "content": source,
            "mode": 0o644,
        }],
    }))
}
