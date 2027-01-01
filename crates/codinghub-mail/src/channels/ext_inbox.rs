//! `m1d`: 1:1 port of `scripts/mail/channels/ext-inbox.mjs`.
//!
//! JS exports mirrored:
//! - `meta` → [`ExtInboxChannel::meta`] + [`param_specs`]
//! - `validateParams` → [`ExtInboxParams::from_params`]
//! - `resolveInboxDir` → [`resolve_inbox_dir`]
//! - `statePaths` → [`state_paths`] / [`ExtInboxPaths`]
//! - `resolveState` → [`resolve_state`]
//! - `stripForbiddenFlags` → [`strip_forbidden_flags`]
//! - `probe` / `deliver` / `idle` / `inject` → `MailChannel` methods
//!
//! Protocol: the seat-side pi/omp extension (`assets/ext-inbox.mjs`) polls
//! `spool.jsonl` and calls `pi.sendUserMessage` (busy ⇒ `deliverAs`, default
//! `followUp`). This channel appends `{id, text, deliverAs}` — never
//! `inbox/*.json` files — and waits for `ack.jsonl` (or an `ext.log` `sent`).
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
    resolve_asset_path, safe_seat_key, seat_key_for_inject, seat_key_of, validate_params_strict,
};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const JS_SOURCE: &str = "scripts/mail/channels/ext-inbox.mjs";
pub const ASSET_NAME: &str = "ext-inbox.mjs";
pub const DELIVER_AS_VALUES: &[&str] = &["followUp", "steer", "nextTurn", "aside"];
pub const FORBIDDEN_EXTENSION_FLAGS: &[&str] = &["-ne", "--no-extensions"];

pub const PARAM_DEFS: &[ParamDef] = &[
    ParamDef {
        key: "enabled",
        kind: ParamKind::Bool,
    },
    ParamDef {
        key: "ackTimeoutMs",
        kind: ParamKind::Num {
            min: 100.0,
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
            min: 20.0,
            max: 2000.0,
        },
    },
    ParamDef {
        key: "deliverAsBusy",
        kind: ParamKind::StrEnum(DELIVER_AS_VALUES),
    },
    ParamDef {
        key: "inboxDir",
        kind: ParamKind::Str,
    },
];
pub const CONTROL_PARAM_KEYS: &[&str] = &["support", "assetPath", "seatKey", "projectRoot"];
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
        ("ackTimeoutMs", num(100.0, 30000.0, 1000.0)),
        ("visibleTimeoutMs", num(500.0, 60000.0, 10000.0)),
        ("pollMs", num(20.0, 2000.0, 100.0)),
        (
            "deliverAsBusy",
            ChannelParamSpec {
                param_type: ParamType::String,
                min: None,
                max: None,
                allowed_values: DELIVER_AS_VALUES.iter().map(|s| s.to_string()).collect(),
                default: json!("followUp"),
            },
        ),
        (
            "inboxDir",
            ChannelParamSpec {
                param_type: ParamType::String,
                min: None,
                max: None,
                allowed_values: Vec::new(),
                default: json!(""),
            },
        ),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtInboxParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub poll_ms: u64,
    pub deliver_as_busy: String,
    pub inbox_dir: String,
    pub asset_path: Option<String>,
    pub seat_key: Option<String>,
    pub project_root: Option<String>,
    pub support: Option<String>,
}

impl ExtInboxParams {
    pub fn from_params(params: &Map<String, Value>) -> Result<Self, String> {
        validate_params_strict(params, PARAM_DEFS, CONTROL_PARAM_KEYS)?;
        Ok(Self {
            enabled: param_bool(params, "enabled", true),
            ack_timeout_ms: param_u64(params, "ackTimeoutMs", 1000),
            visible_timeout_ms: param_u64(params, "visibleTimeoutMs", 10000),
            poll_ms: param_u64(params, "pollMs", 100),
            deliver_as_busy: param_string(params, "deliverAsBusy", "followUp"),
            inbox_dir: param_string(params, "inboxDir", ""),
            asset_path: crate::channels::watch::control_str(params, "assetPath"),
            seat_key: crate::channels::watch::control_str(params, "seatKey"),
            project_root: crate::channels::watch::control_str(params, "projectRoot"),
            support: crate::channels::watch::control_str(params, "support"),
        })
    }
}

/// JS `statePaths(dir)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtInboxPaths {
    pub dir: PathBuf,
    pub state_path: PathBuf,
    pub log_path: PathBuf,
    pub spool_path: PathBuf,
    pub ack_path: PathBuf,
}

pub fn state_paths(dir: &Path) -> ExtInboxPaths {
    ExtInboxPaths {
        dir: dir.to_path_buf(),
        state_path: dir.join("ext.state.json"),
        log_path: dir.join("ext.log"),
        spool_path: dir.join("spool.jsonl"),
        ack_path: dir.join("ack.jsonl"),
    }
}

/// JS `resolveInboxDir`.
pub fn resolve_inbox_dir(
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
        return pr.join("work/runtime/mail-ext").join(seat_key);
    }
    if let Some(xdg) = xdg_runtime_dir
        && !xdg.trim().is_empty()
    {
        return Path::new(xdg.trim())
            .join("codinghub-ext-inbox")
            .join(seat_key);
    }
    std::env::temp_dir()
        .join(format!(
            "codinghub-ext-inbox-{}",
            crate::channels::watch::current_uid()
        ))
        .join(seat_key)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtInboxState {
    pub seat_key: String,
    pub paths: ExtInboxPaths,
}

/// JS `resolveState(ctx, member, params)`.
pub fn resolve_state(
    ctx: &ChannelContext,
    params: &Map<String, Value>,
) -> Result<ExtInboxState, String> {
    let p = ExtInboxParams::from_params(params)?;
    let seat_key = match &p.seat_key {
        Some(s) => safe_seat_key(s),
        None => seat_key_of(ctx, params)?,
    };
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_inbox_dir(&p.inbox_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    Ok(ExtInboxState {
        seat_key,
        paths: state_paths(&dir),
    })
}

/// JS `stripForbiddenFlags(argv)`: drop `-ne` / `--no-extensions` /
/// `--no-extensions=<v>` (launch-side reuse; pi would silently disable the
/// extension and not render the prompt under `-ne`).
pub fn strip_forbidden_flags(argv: &[String]) -> Vec<String> {
    argv.iter()
        .filter(|arg| {
            !FORBIDDEN_EXTENSION_FLAGS.contains(&arg.as_str())
                && !arg.starts_with("--no-extensions=")
        })
        .cloned()
        .collect()
}

/// Foreground argv from the explicit `ctx.fg_argv` field only
/// (`C1436` #5) — never the legacy `extra.fgArgv` / `extra.argv` bags.
fn fg_argv_of(ctx: &ChannelContext) -> Vec<String> {
    ctx.fg_argv.clone().unwrap_or_default()
}

/// JS `extensionsDisabledByArgv`.
fn extensions_disabled_by_argv(ctx: &ChannelContext) -> bool {
    let argv = fg_argv_of(ctx);
    if argv.iter().any(|a| a == "-e") {
        return false;
    }
    argv.iter().any(|a| {
        FORBIDDEN_EXTENSION_FLAGS.contains(&a.as_str()) || a.starts_with("--no-extensions=")
    })
}

type PidAliveFn = std::sync::Arc<dyn Fn(i64) -> bool + Send + Sync>;

#[derive(Debug, Clone)]
struct LoadedAssessment {
    loaded: bool,
    pid: Option<i64>,
    state: Option<Value>,
}

/// ext-inbox channel (`scripts/mail/channels/ext-inbox.mjs`).
pub struct ExtInboxChannel {
    pid_alive: PidAliveFn,
}

impl Default for ExtInboxChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtInboxChannel {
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

    /// JS `assessLoaded`: `ext.state.json` present and its pid alive.
    fn assess_loaded(&self, paths: &ExtInboxPaths) -> LoadedAssessment {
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

    fn find_ack(&self, paths: &ExtInboxPaths, id: &str) -> Option<Value> {
        for rec in read_json_lines(&paths.ack_path) {
            if json_id(&rec).as_deref() == Some(id) {
                return Some(rec);
            }
        }
        for rec in read_json_lines(&paths.log_path) {
            if json_str(&rec, "ev") != Some("sent") {
                continue;
            }
            if json_id(&rec).as_deref() == Some(id) {
                return Some(rec);
            }
        }
        None
    }
}

fn last_agent_event(log_path: &Path) -> Option<String> {
    let records = read_json_lines(log_path);
    for rec in records.iter().rev() {
        let ev = json_str(rec, "ev").or_else(|| json_str(rec, "event"));
        if let Some(ev) = ev
            && (ev == "agent_start" || ev == "agent_end")
        {
            return Some(ev.to_string());
        }
    }
    None
}

impl MailChannel for ExtInboxChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "ext-inbox",
            needs: &[],
        }
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        ExtInboxParams::from_params(params).map(|_| ())
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match ExtInboxParams::from_params(&ctx.params) {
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
                reason: Some("ext_asset_missing".to_string()),
                details: Some(json!({"assetPath": asset_path.display().to_string()})),
            };
        }
        if extensions_disabled_by_argv(ctx) {
            return ChannelProbe {
                available: false,
                reason: Some("extensions_disabled_ne".to_string()),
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
                reason: Some("ext_not_loaded".to_string()),
                details: Some(json!({
                    "pid": a.pid,
                    "inboxDir": st.paths.dir.display().to_string(),
                    "assetPath": asset_path.display().to_string(),
                })),
            };
        }
        let loaded_at = a.state.as_ref().and_then(|s| s.get("loadedAt")).cloned();
        let last_event = a.state.as_ref().and_then(|s| s.get("lastEvent")).cloned();
        ChannelProbe {
            available: true,
            reason: None,
            details: Some(json!({
                "pid": a.pid,
                "loadedAt": loaded_at,
                "lastEvent": last_event,
                "inboxDir": st.paths.dir.display().to_string(),
                "assetPath": asset_path.display().to_string(),
            })),
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        let fail = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "ext-inbox".to_string(),
            delivered: false,
            uncertain: false,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };
        let uncertain = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "ext-inbox".to_string(),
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
        let p = match ExtInboxParams::from_params(&ctx.params) {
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
            Err(e) => return fail("inbox_unavailable", Some(json!({"error": e}))),
        };
        let paths = &st.paths;
        let assessment = self.assess_loaded(paths);
        if !assessment.loaded {
            return fail(
                "ext_not_loaded",
                Some(json!({"inboxDir": paths.dir.display().to_string()})),
            );
        }

        // C1436 #3: ext-inbox receipt id is the trimmed `letter_id` only
        // (no whitespace-to-underscore rewriting, no notification fallback);
        // absent/empty ⇒ fresh random id.
        let id = letter_id_of(ctx).unwrap_or_else(gen_unique_id);
        let entry = json!({
            "id": id,
            "text": ctx.payload,
            "deliverAs": if p.deliver_as_busy.is_empty() { "followUp".to_string() } else { p.deliver_as_busy.clone() },
        });
        let line = format!("{entry}\n");
        if ctx.is_cancelled() {
            return fail("cancelled", None);
        }
        if let Err(e) = ensure_private_dir(&paths.dir) {
            return fail("spool_unavailable", Some(json!({"error": e.to_string()})));
        }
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
                if ack.get("ok") == Some(&Value::Bool(false)) {
                    let reason = json_str(&ack, "err")
                        .map(str::to_string)
                        .unwrap_or_else(|| "send_user_message_failed".to_string());
                    return fail(
                        &reason,
                        Some(
                            json!({"id": id, "mode": ack.get("mode").cloned(), "busy": ack.get("busy").cloned()}),
                        ),
                    );
                }
                let ack_ms = started.elapsed().as_millis() as i64;
                return ChannelOutcome::delivered(
                    "ext-inbox",
                    Some(json!({
                        "id": id,
                        "ackMs": ack_ms,
                        "mode": ack.get("mode").cloned(),
                        "busy": ack.get("busy").cloned(),
                    })),
                );
            }
            if ctx.is_cancelled() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).as_millis() as u64;
            crate::channels::watch::sleep_ms(p.poll_ms.min(remaining).max(1));
        }

        // C1430 / legacy dispatch.mjs:833-899: final ack recheck, then return
        // `unknown` (`uncertain=true`) without retracting.
        if let Some(ack) = self.find_ack(paths, &id) {
            if ack.get("ok") == Some(&Value::Bool(false)) {
                let reason = json_str(&ack, "err")
                    .map(str::to_string)
                    .unwrap_or_else(|| "send_user_message_failed".to_string());
                return fail(
                    &reason,
                    Some(
                        json!({"id": id, "mode": ack.get("mode").cloned(), "busy": ack.get("busy").cloned()}),
                    ),
                );
            }
            let ack_ms = started.elapsed().as_millis() as i64;
            return ChannelOutcome::delivered(
                "ext-inbox",
                Some(
                    json!({"id": id, "ackMs": ack_ms, "mode": ack.get("mode").cloned(), "busy": ack.get("busy").cloned()}),
                ),
            );
        }
        uncertain(
            "ack_timeout",
            Some(json!({"id": id, "spoolPath": paths.spool_path.display().to_string()})),
        )
    }

    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        if ExtInboxParams::from_params(&ctx.params).is_err() {
            return Some(false);
        }
        let st = match resolve_state(ctx, &ctx.params) {
            Ok(s) => s,
            Err(_) => return Some(false),
        };
        let a = self.assess_loaded(&st.paths);
        if !a.loaded {
            return Some(false);
        }
        if let Some(state) = &a.state {
            if state.get("busy") == Some(&Value::Bool(false)) {
                return Some(true);
            }
            if state.get("busy") == Some(&Value::Bool(true)) {
                return Some(false);
            }
        }
        match last_agent_event(&st.paths.log_path).as_deref() {
            Some("agent_end") => Some(true),
            Some("agent_start") => Some(false),
            _ => Some(false),
        }
    }

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let launch = ctx
            .launch_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "missing_launch_path".to_string())?;
        inject_for(ctx.seat.as_deref(), launch, &ctx.params, ctx).map(Some)
    }
}

/// JS `inject(engine, launchPath, params)`: `-e <asset>` + env; never `-ne`.
pub fn inject_for(
    engine_seat: Option<&str>,
    launch_path: &str,
    params: &Map<String, Value>,
    ctx: &ChannelContext,
) -> Result<Value, String> {
    if !LAUNCH_PATHS.contains(&launch_path) {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = ExtInboxParams::from_params(params)?;
    let seat_key = seat_key_for_inject(engine_seat, ctx, params, p.seat_key.clone())?;
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_inbox_dir(&p.inbox_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let asset_path = resolve_asset_path(ctx, params, ASSET_NAME);
    if !asset_readable(&asset_path) {
        return Err("ext_asset_missing".to_string());
    }
    let argv = strip_forbidden_flags(&["-e".to_string(), asset_path.display().to_string()]);
    Ok(json!({
        "argv": argv,
        "env": {
            "CODINGHUB_EXT_INBOX_DIR": dir.display().to_string(),
            "CODINGHUB_EXT_DELIVER_AS_BUSY": if p.deliver_as_busy.is_empty() { "followUp".to_string() } else { p.deliver_as_busy },
        },
        "files": [],
    }))
}
