//! `m1d`: 1:1 port of `scripts/mail/channels/editor.mjs`.
//!
//! JS exports mirrored:
//! - `FILE_PATTERNS` → [`FILE_PATTERNS`]
//! - `meta` → [`EditorChannel::meta`] + [`param_specs`]
//! - `validateParams` → [`EditorParams::from_params`]
//! - `resolveEditorDir` → [`resolve_editor_dir`]
//! - `statePaths` → [`state_paths`] / [`EditorPaths`]
//! - `resolveState` → [`resolve_state`]
//! - `probe` / `deliver` / `inject` → `MailChannel` methods (JS has no `idle`)
//!
//! Protocol: the seat launches with `EDITOR`/`VISUAL` pointed at
//! `assets/editor-wrapper.sh`. Delivery writes a replace command
//! (`cmd.json` + `cmd` + `replace.txt` + `id`, atomic 0600), presses the
//! hotkey (`ctrl+g`), waits for the wrapper's `replace` ack, presses submit
//! (`enter`, C954 screen-verified when a real terminal is available), then
//! writes a `restore` command + hotkey so the wrapper puts the user's
//! original draft back byte-for-byte (restore never re-stashes the current
//! file, per the wrapper contract).
//!
//! C1425 mapping: the hotkey bytes have entered the terminal before the ack
//! wait, so a handshake timeout is irretractable → `uncertain` (the JS
//! `unknown` outcome), never a fall-through second delivery. A wrapper
//! `reject` ack is a definite failure → `failed`.

use crate::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelParamSpec, ChannelProbe, MailChannel,
    ParamType,
};
use crate::channels::watch::{
    ParamDef, ParamKind, absolutize, append_private_line, asset_executable, ensure_private_dir,
    env_of, gen_unique_id, json_i64, json_str, letter_id_of, now_ms_default, param_bool,
    param_string, param_string_list, param_u64, payload_kind, project_root_of, read_json_lines,
    resolve_asset_path, safe_seat_key, seat_key_for_inject, seat_key_of, validate_params_strict,
    wait_until_ms, write_private_atomic,
};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

pub const JS_SOURCE: &str = "scripts/mail/channels/editor.mjs";
pub const ASSET_NAME: &str = "editor-wrapper.sh";

/// JS `FILE_PATTERNS`: the wrapper's built-in known draft-file signatures
/// (`filePatterns` param is the config-side override list for other hosts).
pub const FILE_PATTERNS: &[&str] = &[
    "/tmp/jetski-prompt-*.txt",
    "/tmp/claude-host-*/claude-prompt-*.md",
    "/tmp/pi-editor-*/prompt.md",
    "/tmp/omp-editor-*.omp.md",
    "*/.codex/editor/.tmp*.md",
];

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
        key: "hotkey",
        kind: ParamKind::Str,
    },
    ParamDef {
        key: "submitKey",
        kind: ParamKind::Str,
    },
    ParamDef {
        key: "wrapperTimeoutSec",
        kind: ParamKind::Num {
            min: 2.0,
            max: 60.0,
        },
    },
    ParamDef {
        key: "editorDir",
        kind: ParamKind::Str,
    },
    ParamDef {
        key: "filePatterns",
        kind: ParamKind::StrArray,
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
        ("ackTimeoutMs", num(200.0, 30000.0, 3000.0)),
        ("visibleTimeoutMs", num(500.0, 60000.0, 10000.0)),
        ("hotkey", s("ctrl+g")),
        ("submitKey", s("enter")),
        ("wrapperTimeoutSec", num(2.0, 60.0, 10.0)),
        ("editorDir", s("")),
        (
            "filePatterns",
            ChannelParamSpec {
                param_type: ParamType::Array,
                min: None,
                max: None,
                allowed_values: Vec::new(),
                default: json!([]),
            },
        ),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct EditorParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub hotkey: String,
    pub submit_key: String,
    pub wrapper_timeout_sec: u64,
    pub editor_dir: String,
    pub file_patterns: Vec<String>,
    pub asset_path: Option<String>,
    pub seat_key: Option<String>,
    pub project_root: Option<String>,
    pub support: Option<String>,
}

impl EditorParams {
    pub fn from_params(params: &Map<String, Value>) -> Result<Self, String> {
        validate_params_strict(params, PARAM_DEFS, CONTROL_PARAM_KEYS)?;
        Ok(Self {
            enabled: param_bool(params, "enabled", true),
            ack_timeout_ms: param_u64(params, "ackTimeoutMs", 3000),
            visible_timeout_ms: param_u64(params, "visibleTimeoutMs", 10000),
            hotkey: param_string(params, "hotkey", "ctrl+g"),
            submit_key: param_string(params, "submitKey", "enter"),
            wrapper_timeout_sec: param_u64(params, "wrapperTimeoutSec", 10),
            editor_dir: param_string(params, "editorDir", ""),
            file_patterns: param_string_list(params, "filePatterns"),
            asset_path: crate::channels::watch::control_str(params, "assetPath"),
            seat_key: crate::channels::watch::control_str(params, "seatKey"),
            project_root: crate::channels::watch::control_str(params, "projectRoot"),
            support: crate::channels::watch::control_str(params, "support"),
        })
    }
}

/// JS `statePaths(dir)`.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorPaths {
    pub dir: PathBuf,
    pub ack_path: PathBuf,
    pub log_path: PathBuf,
    pub cmd_path: PathBuf,
    pub cmd_json_path: PathBuf,
    pub text_path: PathBuf,
    pub id_path: PathBuf,
}

pub fn state_paths(dir: &Path) -> EditorPaths {
    EditorPaths {
        dir: dir.to_path_buf(),
        ack_path: dir.join("ack.jsonl"),
        log_path: dir.join("editor.log"),
        cmd_path: dir.join("cmd"),
        cmd_json_path: dir.join("cmd.json"),
        text_path: dir.join("replace.txt"),
        id_path: dir.join("id"),
    }
}

/// JS `resolveEditorDir`.
pub fn resolve_editor_dir(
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
        return pr.join("work/runtime/mail-editor").join(seat_key);
    }
    if let Some(xdg) = xdg_runtime_dir
        && !xdg.trim().is_empty()
    {
        return Path::new(xdg.trim())
            .join("codinghub-editor")
            .join(seat_key);
    }
    std::env::temp_dir()
        .join(format!(
            "codinghub-editor-{}",
            crate::channels::watch::current_uid()
        ))
        .join(seat_key)
}

#[derive(Debug, Clone, PartialEq)]
pub struct EditorState {
    pub seat_key: String,
    pub paths: EditorPaths,
}

/// JS `resolveState(ctx, member, params)`.
pub fn resolve_state(
    ctx: &ChannelContext,
    params: &Map<String, Value>,
) -> Result<EditorState, String> {
    let p = EditorParams::from_params(params)?;
    let seat_key = match &p.seat_key {
        Some(s) => safe_seat_key(s),
        None => seat_key_of(ctx, params)?,
    };
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_editor_dir(&p.editor_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    Ok(EditorState {
        seat_key,
        paths: state_paths(&dir),
    })
}

/// JS `detectBusy`: explicit busy → true; explicit idle → false; else None.
/// Reads explicit `ChannelContext` fields (`busy_override`, `is_busy`, `status_hint`,
/// `definite_idle`) first, falling back to `ctx.extra` only for legacy callers (`C1469` §二.2).
pub fn detect_busy(ctx: &ChannelContext) -> Option<bool> {
    if let Some(b) = ctx.busy_override {
        return Some(b);
    }
    if let Some(b) = ctx.extra.get("busy").and_then(Value::as_bool) {
        return Some(b);
    }
    if ctx.is_busy {
        return Some(true);
    }
    if let Some(s) = ctx.status_hint.as_deref() {
        match s.trim().to_lowercase().as_str() {
            "working" | "busy" | "running" | "active" | "in_progress" | "in-progress"
            | "blocked" => {
                return Some(true);
            }
            "idle" | "done" | "ready" | "waiting" | "waiting_input" => {
                return Some(false);
            }
            _ => {}
        }
    }
    if ctx.definite_idle {
        return Some(false);
    }
    for key in ["hcState", "state", "status"] {
        if let Some(s) = ctx.extra.get(key).and_then(Value::as_str) {
            match s.to_lowercase().as_str() {
                "working" | "busy" | "running" | "active" | "in_progress" | "in-progress"
                | "blocked" => {
                    return Some(true);
                }
                "idle" | "done" | "ready" | "waiting" | "waiting_input" => {
                    return Some(false);
                }
                _ => {}
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyResult {
    pub ok: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnvCheck {
    Ok { checked: bool },
    Mismatch,
    Failed,
}

/// Terminal primitives for the editor handshake. The default backend
/// delegates to `m1b` (`crate::hc` respecting `ctx.hc_runner`,
/// `crate::input::herdr::{read_screen, send_keys}`,
/// `crate::input::lib::{get_input_spec, locate_input}`); tests inject
/// fakes implementing this trait.
pub trait EditorTerminal: Send + Sync {
    fn send_keys(&self, ctx: &ChannelContext, key: &str) -> KeyResult;
    fn read_screen_text(&self, ctx: &ChannelContext) -> Option<String>;
    fn locate(&self, ctx: &ChannelContext, screen: &str)
    -> Option<crate::input::lib::LocateResult>;
    fn can_verify(&self, ctx: &ChannelContext) -> bool;
    fn check_editor_env(&self, ctx: &ChannelContext, wrapper: &Path) -> EnvCheck;
}

/// Default `m1b`-backed terminal: `hc keys/read/get` through
/// `crate::input::herdr` / `crate::hc` (respecting an injected
/// `ctx.hc_runner` when present) and spec-driven locate through
/// `crate::input::lib::{get_input_spec, locate_input}`. No duplicate
/// hc parsing or compact-locate code lives here any more.
pub struct M1bEditorTerminal;

fn env_points_at(value: &str, wrapper: &Path) -> bool {
    let first = match value.split_whitespace().next() {
        Some(f) => f,
        None => return false,
    };
    absolutize(Path::new(first)) == absolutize(wrapper)
}

impl M1bEditorTerminal {
    pub fn new() -> Self {
        Self
    }

    fn term_of(ctx: &ChannelContext) -> Option<String> {
        ctx.terminal.clone().filter(|t| !t.trim().is_empty())
    }
}

impl Default for M1bEditorTerminal {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorTerminal for M1bEditorTerminal {
    fn send_keys(&self, ctx: &ChannelContext, key: &str) -> KeyResult {
        if ctx.is_cancelled() {
            return KeyResult {
                ok: false,
                reason: Some("cancelled".to_string()),
            };
        }
        let term = match Self::term_of(ctx) {
            Some(t) => t,
            None => {
                return KeyResult {
                    ok: false,
                    reason: Some("send_keys_unavailable".to_string()),
                };
            }
        };
        // `hc send` rejects `--key`; a single key goes through `hc keys`
        // (m1b `herdr::send_keys`, or the injected runner when present).
        if ctx.hc_runner.is_some() {
            let r = ctx.hc(&["keys".to_string(), term, key.to_string()], 15_000);
            if r.is_ok() {
                return KeyResult {
                    ok: true,
                    reason: None,
                };
            }
            return KeyResult {
                ok: false,
                reason: Some("send_keys_failed".to_string()),
            };
        }
        let out = crate::input::herdr::send_keys(&term, &[key.to_string()]);
        if out.error.is_none() && out.status == 0 {
            KeyResult {
                ok: true,
                reason: None,
            }
        } else {
            KeyResult {
                ok: false,
                reason: Some("send_keys_failed".to_string()),
            }
        }
    }

    fn read_screen_text(&self, ctx: &ChannelContext) -> Option<String> {
        let term = Self::term_of(ctx)?;
        if ctx.hc_runner.is_some() {
            let r = ctx.hc(&["read".to_string(), term, "--json".to_string()], 10_000);
            if !r.is_ok() {
                return None;
            }
            let v: Value = serde_json::from_str(r.out.trim()).ok()?;
            if v.get("error").is_some_and(|e| !e.is_null()) {
                return None;
            }
            return Some(
                json_str(&v, "text")
                    .map(str::to_string)
                    .unwrap_or_else(|| r.out.clone()),
            );
        }
        let out = crate::input::herdr::read_screen(&term);
        if out.error.is_some() {
            None
        } else {
            Some(out.text)
        }
    }

    fn locate(
        &self,
        ctx: &ChannelContext,
        screen: &str,
    ) -> Option<crate::input::lib::LocateResult> {
        if !crate::input::lib::engine_has_input(&ctx.engine) {
            return None;
        }
        let spec = crate::input::lib::get_input_spec(&ctx.engine);
        let loc = crate::input::lib::locate_input(screen, &spec);
        if loc.state == "ambiguous" || loc.state == "unknown" {
            None
        } else {
            Some(loc)
        }
    }

    fn can_verify(&self, ctx: &ChannelContext) -> bool {
        Self::term_of(ctx).is_some()
            && !ctx.engine.is_empty()
            && (ctx.hc_runner.is_some() || crate::hc::hc_bin().is_some())
    }

    fn check_editor_env(&self, ctx: &ChannelContext, wrapper: &Path) -> EnvCheck {
        // JS readForegroundEditorEnv: unreadable → unchecked-ok (never false alarm).
        // Terminal metadata comes from m1b `hc get` (respecting `ctx.hc_runner`
        // via `ChannelContext::hc_get` → `hc::parse_hc_get_result`).
        let term = match Self::term_of(ctx) {
            Some(t) => t,
            None => return EnvCheck::Ok { checked: false },
        };
        let got = ctx.hc_get(&term);
        let info = match got.terminal {
            Some(t) => t,
            None => return EnvCheck::Ok { checked: false },
        };
        let pid = match info.fg_pid.filter(|p| *p > 0) {
            Some(p) => p,
            None => return EnvCheck::Ok { checked: false },
        };
        let proc_root = ctx
            .proc_root
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| {
                ctx.extra
                    .get("procRoot")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "/proc".to_string());
        let raw = match std::fs::read(Path::new(&proc_root).join(pid.to_string()).join("environ")) {
            Ok(b) => b,
            Err(_) => return EnvCheck::Ok { checked: false },
        };
        let text = String::from_utf8_lossy(&raw);
        let (mut editor, mut visual) = (None::<String>, None::<String>);
        for entry in text.split('\0') {
            if let Some(eq) = entry.find('=') {
                if eq == 0 {
                    continue;
                }
                let (k, v) = (&entry[..eq], &entry[eq + 1..]);
                if k == "EDITOR" {
                    editor = Some(v.to_string());
                } else if k == "VISUAL" {
                    visual = Some(v.to_string());
                }
            }
        }
        if editor.is_none() && visual.is_none() {
            return EnvCheck::Ok { checked: false };
        }
        let hit = editor
            .as_deref()
            .map(|v| env_points_at(v, wrapper))
            .unwrap_or(false)
            || visual
                .as_deref()
                .map(|v| env_points_at(v, wrapper))
                .unwrap_or(false);
        if hit {
            EnvCheck::Ok { checked: true }
        } else {
            EnvCheck::Mismatch
        }
    }
}

fn compact_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// JS `inputShowsPayload`.
fn input_shows_payload(loc: &crate::input::lib::LocateResult, payload: &str) -> bool {
    if loc.state != "draft" {
        return false;
    }
    let got = compact_ws(&loc.text);
    if got.is_empty() {
        return false;
    }
    if let Some(start) = payload.find("〔通知")
        && let Some(end_rel) = payload[start..].find('〕')
    {
        let marker = &payload[start..start + end_rel + '〕'.len_utf8()];
        if got.contains(&compact_ws(marker)) {
            return true;
        }
    }
    let want = compact_ws(payload);
    if want.is_empty() {
        return false;
    }
    if got == want {
        return true;
    }
    let take = want.chars().count().min(24);
    let prefix: String = want.chars().take(take).collect();
    got.contains(&prefix)
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn write_command(
    paths: &EditorPaths,
    id: &str,
    op: &str,
    text: Option<&str>,
) -> Result<(), String> {
    let mut payload = json!({"id": id, "op": op});
    if op == "replace" {
        payload["text"] = json!(text.unwrap_or(""));
    }
    write_private_atomic(&paths.cmd_json_path, &format!("{payload}\n"))
        .map_err(|e| e.to_string())?;
    write_private_atomic(&paths.cmd_path, &format!("{op}\n")).map_err(|e| e.to_string())?;
    if op == "replace" {
        write_private_atomic(&paths.text_path, text.unwrap_or("")).map_err(|e| e.to_string())?;
    }
    write_private_atomic(&paths.id_path, &format!("{id}\n")).map_err(|e| e.to_string())?;
    Ok(())
}

fn cleanup_command(paths: &EditorPaths, id: &str) {
    let current = match std::fs::read_to_string(&paths.id_path) {
        Ok(t) => t.trim().to_string(),
        Err(_) => return,
    };
    if current != id {
        return;
    }
    for f in [
        &paths.cmd_json_path,
        &paths.cmd_path,
        &paths.text_path,
        &paths.id_path,
    ] {
        let _ = std::fs::remove_file(f);
    }
}

fn find_ack(paths: &EditorPaths, id: &str, op: &str) -> Option<Value> {
    let records = read_json_lines(&paths.ack_path);
    for rec in records.iter().rev() {
        match rec.get("id") {
            Some(Value::String(s)) => {
                if s != id {
                    continue;
                }
            }
            Some(Value::Number(n)) => {
                if n.to_string() != id {
                    continue;
                }
            }
            _ => continue,
        }
        if json_str(rec, "op") != Some(op) {
            continue;
        }
        return Some(rec.clone());
    }
    None
}

/// `submit_unverified` diagnostic log (C1441 §一.7, JS `appendVerifyLog`
/// mirror): one structured JSON line carrying `ts`/`t`, `id`, `engine`,
/// `seat` (+`role` alias), `term`, `path`, `action`, `reason`, `promptRow`,
/// `selectedLine`, `expected`, `actual`, `state`, `sawScreen`, `verifyMs`.
/// Lands in `<project_root>/work/mail/<seat>/log/mail-verify.log` when a
/// project root is set, else `<editor_dir>/verify.log`; file mode `0600`
/// via `append_private_line`. Returns whether the line was written.
fn append_submit_unverified_log(
    ctx: &ChannelContext,
    paths: &EditorPaths,
    seat_key: &str,
    id: &str,
    detail: &Value,
) -> bool {
    let field = |key: &str| detail.get(key).cloned().unwrap_or(Value::Null);
    let ts = now_ms_default();
    let record = json!({
        "ts": ts,
        "t": ts,
        "id": id,
        "engine": ctx.engine,
        "seat": seat_key,
        "role": seat_key,
        "term": ctx.terminal.as_deref().unwrap_or_default(),
        "path": "editor",
        "action": "submit",
        "reason": "submit_unverified",
        "promptRow": field("promptRow"),
        "selectedLine": field("selectedLine"),
        "expected": field("expected"),
        "actual": field("actual"),
        "state": field("state"),
        "sawScreen": field("sawScreen"),
        "verifyMs": field("verifyMs"),
    });
    let log_path = match project_root_of(ctx, &ctx.params) {
        Some(root) => root
            .join("work/mail")
            .join(seat_key)
            .join("log/mail-verify.log"),
        None => paths.dir.join("verify.log"),
    };
    if let Some(parent) = log_path.parent()
        && ensure_private_dir(parent).is_err()
    {
        return false;
    }
    append_private_line(&log_path, &format!("{record}\n")).is_ok()
}

/// editor channel (`scripts/mail/channels/editor.mjs`).
pub struct EditorChannel {
    terminal: Arc<dyn EditorTerminal>,
}

impl Default for EditorChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorChannel {
    pub fn new() -> Self {
        Self::with_terminal(Arc::new(M1bEditorTerminal::new()))
    }

    pub fn with_terminal(terminal: Arc<dyn EditorTerminal>) -> Self {
        Self { terminal }
    }
}

impl MailChannel for EditorChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "editor",
            needs: &["screen", "stash"],
        }
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        EditorParams::from_params(params).map(|_| ())
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match EditorParams::from_params(&ctx.params) {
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
        let wrapper_path = resolve_asset_path(ctx, &ctx.params, ASSET_NAME);
        if !asset_executable(&wrapper_path) {
            return ChannelProbe {
                available: false,
                reason: Some("wrapper_missing".to_string()),
                details: Some(json!({"wrapperPath": wrapper_path.display().to_string()})),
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
        if let Err(e) = ensure_private_dir(&st.paths.dir) {
            return ChannelProbe {
                available: false,
                reason: Some("editor_dir_unavailable".to_string()),
                details: Some(json!({"error": e.to_string()})),
            };
        }
        let busy = detect_busy(ctx);
        if busy == Some(true) {
            return ChannelProbe {
                available: false,
                reason: Some("editor_requires_idle".to_string()),
                details: Some(json!({
                    "editorDir": st.paths.dir.display().to_string(),
                    "wrapperPath": wrapper_path.display().to_string(),
                })),
            };
        }
        let (env_checked, env_ok, env_reason) =
            match self.terminal.check_editor_env(ctx, &wrapper_path) {
                EnvCheck::Ok { checked } => (checked, true, None::<&str>),
                EnvCheck::Mismatch => (true, false, Some("editor_env_mismatch")),
                EnvCheck::Failed => (true, false, Some("editor_env_check_failed")),
            };
        if !env_ok {
            return ChannelProbe {
                available: false,
                reason: Some(env_reason.unwrap_or("editor_env_mismatch").to_string()),
                details: Some(json!({
                    "editorDir": st.paths.dir.display().to_string(),
                    "wrapperPath": wrapper_path.display().to_string(),
                })),
            };
        }
        let idle: Value = match busy {
            Some(true) => json!(false),
            Some(false) => json!(true),
            None => Value::Null,
        };
        ChannelProbe {
            available: true,
            reason: None,
            details: Some(json!({
                "wrapperPath": wrapper_path.display().to_string(),
                "editorDir": st.paths.dir.display().to_string(),
                "idle": idle,
                "envChecked": env_checked,
            })),
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        let fail = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "editor".to_string(),
            delivered: false,
            uncertain: false,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };
        let uncertain = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "editor".to_string(),
            delivered: false,
            uncertain: true,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };

        let kind = payload_kind(ctx);
        if kind != "mail-notify" && kind != "raw-command" {
            return fail(&format!("unsupported_payload_kind:{kind}"), None);
        }
        let p = match EditorParams::from_params(&ctx.params) {
            Ok(p) => p,
            Err(e) => return fail("invalid_params", Some(json!({"errors": e}))),
        };
        if !p.enabled {
            return fail("disabled", None);
        }
        if ctx.payload.is_empty() {
            return fail("empty_text", None);
        }
        if detect_busy(ctx) == Some(true) {
            return fail("editor_busy_unsupported", None);
        }
        let wrapper_path = resolve_asset_path(ctx, &ctx.params, ASSET_NAME);
        if !asset_executable(&wrapper_path) {
            return fail(
                "wrapper_missing",
                Some(json!({"wrapperPath": wrapper_path.display().to_string()})),
            );
        }
        let st = match resolve_state(ctx, &ctx.params) {
            Ok(s) => s,
            Err(e) if e == "missing_seat_key" => {
                return fail("missing_seat_key", Some(json!({"error": e})));
            }
            Err(e) => return fail("editor_dir_unavailable", Some(json!({"error": e}))),
        };
        let paths = &st.paths;
        if let Err(e) = ensure_private_dir(&paths.dir) {
            return fail(
                "editor_dir_unavailable",
                Some(json!({"error": e.to_string()})),
            );
        }

        // C1436 #3: receipt id is the trimmed `letter_id` only; absent/empty
        // ⇒ fresh random id — never `ctx.notification_id`.
        let id = letter_id_of(ctx).unwrap_or_else(gen_unique_id);
        // C1434 §二.7: the ack deadline starts BEFORE writing the command
        // files (`cmd.json` / `cmd` / `replace.txt`), matching JS editor.
        let started = Instant::now();
        let ack_deadline = started + std::time::Duration::from_millis(p.ack_timeout_ms);

        if ctx.is_cancelled() {
            return fail("cancelled", None);
        }
        if let Err(e) = write_command(paths, &id, "replace", Some(&ctx.payload)) {
            return fail("command_write_failed", Some(json!({"error": e})));
        }
        if ctx.is_cancelled() {
            cleanup_command(paths, &id);
            return fail("cancelled", None);
        }
        let hotkey_sent = self.terminal.send_keys(ctx, &p.hotkey);
        if !hotkey_sent.ok {
            cleanup_command(paths, &id);
            let reason = hotkey_sent
                .reason
                .unwrap_or_else(|| "send_keys_failed".to_string());
            return fail(&reason, Some(json!({"id": id})));
        }

        let remaining_ms = ack_deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        let replace_ack = if remaining_ms == 0 {
            // C1441 §一.7: the deadline may already have passed while the
            // hotkey was being sent, yet the wrapper ack can be on disk —
            // check once (JS loop checks `findAck` before the deadline)
            // before declaring a handshake timeout.
            find_ack(paths, &id, "replace").or_else(|| find_ack(paths, &id, "reject"))
        } else {
            wait_until_ms(
                || {
                    if let Some(a) =
                        find_ack(paths, &id, "replace").or_else(|| find_ack(paths, &id, "reject"))
                    {
                        return Some(Some(a));
                    }
                    if ctx.is_cancelled() {
                        return Some(None);
                    }
                    None
                },
                remaining_ms,
                50,
            )
            .flatten()
        };
        let replace_ack = match replace_ack {
            Some(a) => a,
            None => {
                cleanup_command(paths, &id);
                return uncertain("editor_handshake_timeout", Some(json!({"id": id})));
            }
        };
        if json_str(&replace_ack, "op") == Some("reject")
            || replace_ack.get("ok") == Some(&Value::Bool(false))
        {
            cleanup_command(paths, &id);
            let reason = json_str(&replace_ack, "reason")
                .map(str::to_string)
                .unwrap_or_else(|| "wrapper_rejected".to_string());
            return fail(&reason, Some(json!({"id": id})));
        }

        let ack_ms = started.elapsed().as_millis() as i64;
        let draft_bytes = json_i64(&replace_ack, "draftBytes").unwrap_or(0);

        // C954: wait for the composer to actually show our text, submit, and
        // verify the box no longer holds this letter (max 2 submits).
        let can_verify = self.terminal.can_verify(ctx);
        if can_verify {
            let visible_ms = p.visible_timeout_ms.clamp(200, 800);
            let _ = wait_until_ms(
                || {
                    if ctx.is_cancelled() {
                        return Some(());
                    }
                    let text = self.terminal.read_screen_text(ctx)?;
                    let loc = self.terminal.locate(ctx, &text)?;
                    if input_shows_payload(&loc, &ctx.payload) {
                        Some(())
                    } else {
                        None
                    }
                },
                visible_ms,
                80,
            );
        }
        let attempts = if can_verify { 2 } else { 1 };
        let mut submitted = false;
        let mut last_diag: Option<Value> = None;
        for attempt in 1..=attempts {
            if ctx.is_cancelled() {
                return if attempt == 1 {
                    fail("cancelled", Some(json!({"id": id})))
                } else {
                    uncertain("cancelled", Some(json!({"id": id})))
                };
            }
            let submit_sent = self.terminal.send_keys(ctx, &p.submit_key);
            if !submit_sent.ok {
                return fail("submit_key_failed", Some(json!({"id": id})));
            }
            if !can_verify {
                submitted = true;
                break;
            }
            let verify_ms = p.visible_timeout_ms.clamp(300, 500);
            let mut last_screen: Option<String> = None;
            let mut last_loc: Option<crate::input::lib::LocateResult> = None;
            let ok = wait_until_ms(
                || {
                    if ctx.is_cancelled() {
                        return Some(false);
                    }
                    let text = self.terminal.read_screen_text(ctx)?;
                    let loc = self.terminal.locate(ctx, &text);
                    last_screen = Some(text);
                    last_loc = loc.clone();
                    let loc = loc?;
                    if loc.state == "ready" || loc.state == "placeholder" {
                        return Some(true);
                    }
                    if loc.state == "draft" && !input_shows_payload(&loc, &ctx.payload) {
                        return Some(true);
                    }
                    None
                },
                verify_ms,
                80,
            );
            if ok == Some(true) {
                submitted = true;
                break;
            }
            if ok == Some(false) || ctx.is_cancelled() {
                return uncertain("cancelled", Some(json!({"id": id})));
            }
            let prompt_row = last_loc.as_ref().and_then(|l| l.prompt_row);
            let selected_line = prompt_row.and_then(|r| {
                let r = usize::try_from(r).ok()?;
                last_screen
                    .as_ref()
                    .and_then(|t| t.lines().nth(r))
                    .map(|l| truncate_chars(l, 240))
            });
            last_diag = Some(json!({
                "promptRow": prompt_row,
                "selectedLine": selected_line,
                "expected": truncate_chars(&ctx.payload, 300),
                "actual": last_loc.as_ref().map(|l| truncate_chars(&l.text, 300)),
                "state": last_loc.as_ref().map(|l| l.state.clone()),
                "sawScreen": last_screen.is_some(),
                "verifyMs": verify_ms,
            }));
        }
        if !submitted {
            let mut detail = last_diag.unwrap_or_else(|| {
                json!({
                    "promptRow": null,
                    "selectedLine": null,
                    "expected": truncate_chars(&ctx.payload, 300),
                    "actual": null,
                    "state": null,
                    "sawScreen": false,
                    "verifyMs": p.visible_timeout_ms.clamp(300, 500),
                })
            });
            // Structured diagnostic line (C1441 §一.7); `logged` reports
            // whether the append actually landed on disk.
            let logged = append_submit_unverified_log(ctx, paths, &st.seat_key, &id, &detail);
            detail["logged"] = json!(logged);
            return fail("submit_unverified", Some(detail));
        }

        // Restore the user's original draft (wrapper-side, byte-for-byte).
        let mut draft_restored = false;
        if draft_bytes > 0 {
            if ctx.is_cancelled() {
                return ChannelOutcome::delivered(
                    "editor",
                    Some(json!({
                        "id": id,
                        "ackMs": ack_ms,
                        "draftRestored": false,
                        "restoreError": "cancelled",
                    })),
                );
            }
            let wrote = write_command(paths, &id, "restore", None);
            if wrote.is_err() {
                let mut ack = json!({"id": id, "ackMs": ack_ms, "draftRestored": false});
                ack["restoreError"] = json!(
                    wrote
                        .err()
                        .unwrap_or_else(|| "restore_write_failed".to_string())
                );
                return ChannelOutcome::delivered("editor", Some(ack));
            }
            if ctx.is_cancelled() {
                cleanup_command(paths, &id);
                return ChannelOutcome::delivered(
                    "editor",
                    Some(json!({
                        "id": id,
                        "ackMs": ack_ms,
                        "draftRestored": false,
                        "restoreError": "cancelled",
                    })),
                );
            }
            let restore_sent = self.terminal.send_keys(ctx, &p.hotkey);
            if restore_sent.ok {
                if let Some(ack) = wait_until_ms(
                    || {
                        if let Some(a) = find_ack(paths, &id, "restore") {
                            return Some(Some(a));
                        }
                        if ctx.is_cancelled() {
                            return Some(None);
                        }
                        None
                    },
                    p.ack_timeout_ms,
                    50,
                )
                .flatten()
                {
                    draft_restored = ack.get("ok") == Some(&Value::Bool(true));
                }
                if !draft_restored {
                    cleanup_command(paths, &id);
                }
            } else {
                cleanup_command(paths, &id);
            }
        }

        ChannelOutcome::delivered(
            "editor",
            Some(json!({"id": id, "ackMs": ack_ms, "draftRestored": draft_restored})),
        )
    }

    // JS exports no `idle` for editor: trait default (`None`) applies.

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let launch = ctx
            .launch_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "missing_launch_path".to_string())?;
        inject_for(ctx.seat.as_deref(), launch, &ctx.params, ctx).map(Some)
    }
}

/// JS `inject(engine, launchPath, params)`: EDITOR/VISUAL → wrapper + env.
pub fn inject_for(
    engine_seat: Option<&str>,
    launch_path: &str,
    params: &Map<String, Value>,
    ctx: &ChannelContext,
) -> Result<Value, String> {
    if !LAUNCH_PATHS.contains(&launch_path) {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = EditorParams::from_params(params)?;
    let seat_key = seat_key_for_inject(engine_seat, ctx, params, p.seat_key.clone())?;
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_editor_dir(&p.editor_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let wrapper_path = resolve_asset_path(ctx, params, ASSET_NAME);
    if !wrapper_path.exists() {
        return Err("wrapper_missing".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&wrapper_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(json!({
        "argv": [],
        "env": {
            "EDITOR": wrapper_path.display().to_string(),
            "VISUAL": wrapper_path.display().to_string(),
            "CODINGHUB_EDITOR_DIR": dir.display().to_string(),
            "CODINGHUB_EDITOR_TIMEOUT": p.wrapper_timeout_sec.to_string(),
        },
        "files": [],
    }))
}
