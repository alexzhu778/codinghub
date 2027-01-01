//! `m1c`: 1:1 port of `scripts/mail/channels/claude-stop-hook.mjs`.
//!
//! JS exports mirrored:
//! - `meta` (`ClaudeStopHookChannel::meta` / `channel_meta`)
//! - `validateParams` (`validate_params`)
//! - `statePaths` (`state_paths`)
//! - `resolveState` (`resolve_state`)
//! - `probe` (`ClaudeStopHookChannel::probe`)
//! - `deliver` (`ClaudeStopHookChannel::deliver`)
//! - `removeSpoolEntry` (`remove_spool_entry`)
//! - `inject` (`ClaudeStopHookChannel::inject` / `inject_for_launch`)

use crate::channel::{ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LAUNCH_PATHS: &[&str] = &["panel", "revive", "rotate"];
const BUSY_STATUS_VALUES: &[&str] = &[
    "working",
    "busy",
    "running",
    "active",
    "in_progress",
    "in-progress",
];
const IDLE_STATUS_VALUES: &[&str] = &["idle", "done", "ready", "waiting", "waiting_input"];

static SEQ_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Validated parameters for `claude-stop-hook` (mirrors JS `meta.params` + control keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeStopHookParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub max_chain: u64,
    pub poll_ms: u64,
    pub spool_dir: String,
    // Control keys
    pub support: Option<String>,
    pub asset_path: Option<String>,
    pub seat_key: Option<String>,
    pub project_root: Option<String>,
}

impl Default for ClaudeStopHookParams {
    fn default() -> Self {
        Self {
            enabled: true,
            ack_timeout_ms: 1_000,
            visible_timeout_ms: 5_000,
            max_chain: 8,
            poll_ms: 50,
            spool_dir: String::new(),
            support: None,
            asset_path: None,
            seat_key: None,
            project_root: None,
        }
    }
}

/// Fixed filenames inside a seat's stop-hook spool directory (mirrors JS `statePaths`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopHookStatePaths {
    pub dir: PathBuf,
    pub spool_path: PathBuf,
    pub log_path: PathBuf,
    pub counter_path: PathBuf,
}

/// Resolved seat stop-hook state (mirrors JS `resolveState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopHookState {
    pub seat_key: String,
    pub dir: PathBuf,
    pub spool_path: PathBuf,
    pub log_path: PathBuf,
    pub counter_path: PathBuf,
}

/// Result of `remove_spool_entry` (mirrors JS `removeSpoolEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveSpoolResult {
    pub removed: bool,
    pub remaining: usize,
    pub spool_path: Option<PathBuf>,
    pub error: Option<String>,
}

/// Static metadata for `claude-stop-hook`.
pub fn channel_meta() -> ChannelMeta {
    ChannelMeta {
        name: "claude-stop-hook",
        needs: &[],
    }
}

fn parse_finite_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

/// Strict parameter validation (mirrors JS `validateParams`).
pub fn validate_params(params: &Map<String, Value>) -> Result<ClaudeStopHookParams, Vec<String>> {
    let mut errors = Vec::new();
    let mut out = ClaudeStopHookParams::default();

    for (key, value) in params {
        match key.as_str() {
            "enabled" => match value.as_bool() {
                Some(v) => out.enabled = v,
                None => errors.push("enabled: expected boolean".to_string()),
            },
            "ackTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 100.0 => errors.push("ackTimeoutMs: below minimum 100".to_string()),
                Some(n) if n > 30_000.0 => {
                    errors.push("ackTimeoutMs: above maximum 30000".to_string())
                }
                Some(n) => out.ack_timeout_ms = n.round() as u64,
                None => errors.push("ackTimeoutMs: expected number".to_string()),
            },
            "visibleTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 500.0 => {
                    errors.push("visibleTimeoutMs: below minimum 500".to_string())
                }
                Some(n) if n > 60_000.0 => {
                    errors.push("visibleTimeoutMs: above maximum 60000".to_string())
                }
                Some(n) => out.visible_timeout_ms = n.round() as u64,
                None => errors.push("visibleTimeoutMs: expected number".to_string()),
            },
            "maxChain" => match parse_finite_number(value) {
                Some(n) if n < 1.0 => errors.push("maxChain: below minimum 1".to_string()),
                Some(n) if n > 32.0 => errors.push("maxChain: above maximum 32".to_string()),
                Some(n) => out.max_chain = n.round() as u64,
                None => errors.push("maxChain: expected number".to_string()),
            },
            "pollMs" => match parse_finite_number(value) {
                Some(n) if n < 20.0 => errors.push("pollMs: below minimum 20".to_string()),
                Some(n) if n > 1_000.0 => errors.push("pollMs: above maximum 1000".to_string()),
                Some(n) => out.poll_ms = n.round() as u64,
                None => errors.push("pollMs: expected number".to_string()),
            },
            "spoolDir" => match value.as_str() {
                Some(s) => out.spool_dir = s.to_string(),
                None => errors.push("spoolDir: expected string".to_string()),
            },
            "support" => match value.as_str() {
                Some("yes") | Some("no") => {
                    out.support = value.as_str().map(str::to_string);
                }
                _ => errors.push("support: expected \"yes\" or \"no\"".to_string()),
            },
            "assetPath" => match value.as_str() {
                Some(s) => out.asset_path = Some(s.to_string()),
                None => errors.push("assetPath: expected string".to_string()),
            },
            "seatKey" => match value.as_str() {
                Some(s) => out.seat_key = Some(s.to_string()),
                None => errors.push("seatKey: expected string".to_string()),
            },
            "projectRoot" => match value.as_str() {
                Some(s) => out.project_root = Some(s.to_string()),
                None => errors.push("projectRoot: expected string".to_string()),
            },
            other => errors.push(format!("{other}: unknown parameter")),
        }
    }

    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// Sanitizes a seat key; returns `Err("missing_seat_key")` when empty (C1431 #6: never fall back to `"default"`).
fn safe_seat_key(raw: Option<&str>) -> Result<String, String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Err("missing_seat_key".to_string());
    }
    let mut cleaned = String::with_capacity(trimmed.len());
    let mut prev_bad = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            cleaned.push(ch);
            prev_bad = false;
        } else if !prev_bad {
            cleaned.push('_');
            prev_bad = true;
        }
    }
    let cleaned = if cleaned.starts_with('.') {
        format!("_{}", cleaned.trim_start_matches('.'))
    } else {
        cleaned
    };
    let mut collapsed = cleaned;
    while collapsed.contains("..") {
        collapsed = collapsed.replace("..", "_");
    }
    if collapsed.is_empty() || collapsed.chars().all(|c| c == '_') {
        Err("missing_seat_key".to_string())
    } else {
        Ok(collapsed)
    }
}

fn resolve_spool_dir(
    project_root: Option<&Path>,
    explicit_dir: &str,
    seat_key: &str,
    env: &std::collections::BTreeMap<String, String>,
) -> PathBuf {
    let explicit = explicit_dir.trim();
    if !explicit.is_empty() {
        return PathBuf::from(explicit);
    }
    if let Some(root) = project_root
        && !root.as_os_str().is_empty()
    {
        return root
            .join("work")
            .join("runtime")
            .join("mail-spool")
            .join(seat_key);
    }
    if let Some(xdg) = env
        .get("XDG_RUNTIME_DIR")
        .cloned()
        .or_else(|| std::env::var("XDG_RUNTIME_DIR").ok())
    {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("codinghub-claude-hook")
                .join(seat_key);
        }
    }
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir()
        .join(format!("codinghub-claude-hook-{uid}"))
        .join(seat_key)
}

fn make_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Mirrors JS `statePaths(dir)` (all paths normalized to absolute).
pub fn state_paths(dir: &Path) -> StopHookStatePaths {
    let abs_dir = make_absolute(dir);
    StopHookStatePaths {
        spool_path: abs_dir.join("hook-spool.jsonl"),
        log_path: abs_dir.join("hook.log"),
        counter_path: abs_dir.join("hook-chain-count"),
        dir: abs_dir,
    }
}

/// Mirrors JS `resolveState(ctx, member, params)` (C1431 #6 + C1444 explicit fields:
/// seatKey -> ctx.seat -> ctx.role -> ctx.terminal; never reads identity from `ctx.extra`).
pub fn resolve_state(
    ctx: &ChannelContext,
    params: &Map<String, Value>,
) -> Result<StopHookState, String> {
    let p = validate_params(params).map_err(|e| format!("invalid_params:{}", e.join("; ")))?;
    let seat_raw = p
        .seat_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ctx.seat.as_deref().filter(|s| !s.trim().is_empty()))
        .or_else(|| ctx.role.as_deref().filter(|s| !s.trim().is_empty()))
        .or_else(|| ctx.terminal.as_deref().filter(|s| !s.trim().is_empty()));
    let seat_key = safe_seat_key(seat_raw)?;
    let project_root = p
        .project_root
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| ctx.project_root.clone());
    let dir = resolve_spool_dir(project_root.as_deref(), &p.spool_dir, &seat_key, &ctx.env);
    let paths = state_paths(&dir);
    Ok(StopHookState {
        seat_key,
        dir: paths.dir,
        spool_path: paths.spool_path,
        log_path: paths.log_path,
        counter_path: paths.counter_path,
    })
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;
    if !existed {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private_file_atomic(file: &Path, content: &str) -> std::io::Result<()> {
    let seq = SEQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = file.with_file_name(format!(
        "{}.tmp-{}-{seq}",
        file.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    if let Err(err) = fs::rename(&tmp, file) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn append_private_line(file: &Path, line: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(file)?;
    f.write_all(line.as_bytes())?;
    let _ = fs::set_permissions(file, fs::Permissions::from_mode(0o600));
    Ok(())
}

const ASSET_NAME: &str = "claude-stop-hook.sh";

/// Resolves the stop-hook asset path: explicit `ctx.asset_path` first, then `m1d`'s shared [`crate::channels::watch::resolve_asset_path`] (`C1444` #9 + `C1455` #4).
fn resolve_asset_path(ctx: &ChannelContext, params: &Map<String, Value>) -> PathBuf {
    if let Some(p) = ctx
        .asset_path
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        return make_absolute(p);
    }
    crate::channels::watch::resolve_asset_path(ctx, params, ASSET_NAME)
}

fn asset_ready(path: &Path) -> bool {
    fs::File::open(path).is_ok()
}

/// Definite idle → `Some(true)`; definite busy → `Some(false)`; unknown → `None`.
/// Mirrors JS `detectIdle` + `detectIdleViaHc` (`C1431` #5 + `C1444` #8):
/// - `ctx.is_busy` takes precedence first.
/// - When querying live terminal via `ctx.hc_get(term)`, anything NOT explicitly busy
///   (non-live, idle/done/blocked/unknown/missing status, or hc error) is rejected as idle
///   (`Some(true)`), never falling through to `None` write-and-wait.
fn detect_idle(ctx: &ChannelContext) -> Option<bool> {
    if ctx.is_busy {
        return Some(false);
    }
    if let Some(term) = ctx.terminal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let outcome = ctx.hc_get(term);
        if let Some(t) = outcome.terminal
            && t.state.as_deref() == Some("live")
        {
            let st = t.status.as_ref().and_then(|v| {
                v.get("state")
                    .or_else(|| v.get("status"))
                    .or_else(|| v.get("app"))
                    .and_then(Value::as_str)
            });
            if let Some(s) = st {
                let norm = s.trim().to_ascii_lowercase();
                if BUSY_STATUS_VALUES.contains(&norm.as_str()) {
                    return Some(false);
                }
            }
        }
        // Anything not explicitly busy on live hc check is rejected as idle (C1444 #8).
        return Some(true);
    }
    if let Some(busy) = ctx.busy_override {
        return Some(!busy);
    }
    if let Some(state) = ctx.status_hint.as_deref() {
        let norm = state.trim().to_ascii_lowercase();
        if BUSY_STATUS_VALUES.contains(&norm.as_str()) {
            return Some(false);
        }
        if IDLE_STATUS_VALUES.contains(&norm.as_str()) {
            return Some(true);
        }
        return None;
    }
    if ctx.definite_idle {
        return Some(true);
    }
    None
}

fn find_block_ack(log_path: &Path, id: &str) -> Option<Value> {
    let text = fs::read_to_string(log_path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if record.get("action").and_then(Value::as_str) == Some("block") {
            let rec_id = record.get("id").and_then(|v| match v {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            });
            if rec_id == Some(id) {
                return Some(record);
            }
        }
    }
    None
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn generate_uuid_v4_like() -> String {
    let t = now_ms() as u128;
    let seq = SEQ_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;
    let a = ((t ^ (seq << 17)) & 0xffff_ffff) as u32;
    let b = (((t >> 32) ^ pid) & 0xffff) as u16;
    let c = (0x4000 | (((seq * 2654435761) >> 8) & 0x0fff)) as u16;
    let d = (0x8000 | ((t ^ (seq * 40503)) & 0x3fff)) as u16;
    let e = ((t.wrapping_mul(6364136223846793005) ^ (seq << 23) ^ pid) & 0xffff_ffff_ffff) as u64;
    format!("{a:08x}-{b:04x}-{c:04x}-{d:04x}-{e:012x}")
}

/// Mirrors JS `removeSpoolEntry(ctx, member, letterId, params)`.
///
/// Removes only JSON lines whose `id` matches `letter_id`, leaving plain-text legacy
/// lines untouched. Writes back atomically with mode `0600`.
pub fn remove_spool_entry(
    ctx: &ChannelContext,
    letter_id: &str,
    params: &Map<String, Value>,
) -> RemoveSpoolResult {
    let state = match resolve_state(ctx, params) {
        Ok(s) => s,
        Err(err) => {
            return RemoveSpoolResult {
                removed: false,
                remaining: 0,
                spool_path: None,
                error: Some(err),
            };
        }
    };
    if !state.spool_path.exists() {
        return RemoveSpoolResult {
            removed: false,
            remaining: 0,
            spool_path: Some(state.spool_path),
            error: None,
        };
    }
    let content = match fs::read_to_string(&state.spool_path) {
        Ok(c) => c,
        Err(err) => {
            return RemoveSpoolResult {
                removed: false,
                remaining: 0,
                spool_path: Some(state.spool_path),
                error: Some(err.to_string()),
            };
        }
    };

    let mut removed = false;
    let mut kept = Vec::new();
    let lines: Vec<&str> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    for line in &lines {
        let matched = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| {
                v.as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(|idv| match idv {
                        Value::String(s) => Some(s.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
            })
            .map(|id| id == letter_id)
            .unwrap_or(false);
        if matched {
            removed = true;
        } else {
            kept.push(*line);
        }
    }

    if removed {
        if let Some(parent) = state.spool_path.parent()
            && let Err(err) = ensure_private_dir(parent)
        {
            return RemoveSpoolResult {
                removed: false,
                remaining: lines.len(),
                spool_path: Some(state.spool_path),
                error: Some(err.to_string()),
            };
        }
        let body = if kept.is_empty() {
            String::new()
        } else {
            format!("{}\n", kept.join("\n"))
        };
        if let Err(err) = write_private_file_atomic(&state.spool_path, &body) {
            return RemoveSpoolResult {
                removed: false,
                remaining: lines.len(),
                spool_path: Some(state.spool_path),
                error: Some(err.to_string()),
            };
        }
    }

    RemoveSpoolResult {
        removed,
        remaining: kept.len(),
        spool_path: Some(state.spool_path),
        error: None,
    }
}

/// Mirrors JS `inject(engine, launchPath, params)` (C1444 #7 & #9).
pub fn inject_for_launch(
    engine_or_seat: Option<&str>,
    launch_path: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let empty_env = std::collections::BTreeMap::new();
    inject_for_launch_with_context(engine_or_seat, None, launch_path, params, &empty_env)
}

/// Launch inject preserving `ctx.project_root` and `ctx.env` so `MailChannel::inject`
/// resolves the exact same spool directory and asset path as `deliver` (`C1444` #7 & #9).
pub fn inject_for_launch_with_context(
    engine_or_seat: Option<&str>,
    ctx_project_root: Option<&Path>,
    launch_path: &str,
    params: &Map<String, Value>,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<Value, String> {
    if !LAUNCH_PATHS.contains(&launch_path) {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = validate_params(params).map_err(|e| format!("invalid_params:{}", e.join("; ")))?;
    // C1444 #7: filter empty seatKey identically to `resolve_state` / `deliver`.
    let seat_raw = p
        .seat_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| engine_or_seat.filter(|s| !s.trim().is_empty()));
    let seat_key = safe_seat_key(seat_raw)?;
    let project_root = p
        .project_root
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| ctx_project_root.map(Path::to_path_buf));
    let dir = resolve_spool_dir(project_root.as_deref(), &p.spool_dir, &seat_key, env);
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let paths = state_paths(&dir);

    let mut dummy_ctx =
        ChannelContext::new("claude", crate::channel::PayloadKind::MailNotify, "");
    dummy_ctx.project_root = project_root;
    let asset = resolve_asset_path(&dummy_ctx, params);
    let asset_json = serde_json::to_string(&asset.to_string_lossy().to_string())
        .unwrap_or_else(|_| "\"\"".to_string());
    let settings = json!({
        "hooks": {
            "Stop": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": asset_json,
                        }
                    ]
                }
            ]
        }
    });

    Ok(json!({
        "argv": ["--settings", settings.to_string()],
        "env": {
            "CODINGHUB_CLAUDE_HOOK_SPOOL": paths.spool_path.to_string_lossy(),
            "CODINGHUB_CLAUDE_HOOK_LOG": paths.log_path.to_string_lossy(),
            "CODINGHUB_CLAUDE_HOOK_COUNTER": paths.counter_path.to_string_lossy(),
            "CODINGHUB_CLAUDE_HOOK_MAX_CHAIN": p.max_chain.to_string(),
        },
        "files": [],
    }))
}

/// Channel implementation for `claude-stop-hook` (owned by `m1c`).
pub struct ClaudeStopHookChannel;

impl MailChannel for ClaudeStopHookChannel {
    fn meta(&self) -> ChannelMeta {
        channel_meta()
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        validate_params(params)
            .map(|_| ())
            .map_err(|e| e.join("; "))
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                return ChannelProbe {
                    available: false,
                    reason: Some("invalid_params".to_string()),
                    details: Some(json!({ "errors": errs })),
                };
            }
        };
        if !p.enabled {
            return ChannelProbe::unavailable("disabled");
        }
        let asset_path = resolve_asset_path(ctx, &ctx.params);
        if !asset_ready(&asset_path) {
            return ChannelProbe {
                available: false,
                reason: Some("hook_asset_missing".to_string()),
                details: Some(json!({ "assetPath": asset_path.to_string_lossy() })),
            };
        }
        let idle = detect_idle(ctx);
        let allow_idle = ctx.allow_idle_probe;
        if idle == Some(true) && !allow_idle {
            return ChannelProbe {
                available: false,
                reason: Some("hook_requires_active_turn".to_string()),
                details: Some(json!({ "assetPath": asset_path.to_string_lossy() })),
            };
        }
        let busy_val = match idle {
            Some(false) => Value::Bool(true),
            Some(true) => Value::Bool(false),
            None => Value::Null,
        };
        ChannelProbe {
            available: true,
            reason: None,
            details: Some(json!({
                "assetPath": asset_path.to_string_lossy(),
                "busy": busy_val,
            })),
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        if ctx.payload_kind == crate::channel::PayloadKind::RawCommand {
            return ChannelOutcome::failed("claude-stop-hook", "raw_command_unsupported");
        }
        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                let mut out = ChannelOutcome::failed("claude-stop-hook", "invalid_params");
                out.details = Some(json!({ "errors": errs }));
                return out;
            }
        };
        if !p.enabled {
            return ChannelOutcome::failed("claude-stop-hook", "disabled");
        }
        if ctx.payload.is_empty() {
            return ChannelOutcome::failed("claude-stop-hook", "empty_text");
        }
        if detect_idle(ctx) == Some(true) {
            return ChannelOutcome::failed("claude-stop-hook", "idle_cannot_trigger_stop_hook");
        }

        let state = match resolve_state(ctx, &ctx.params) {
            Ok(s) => s,
            Err(err) => {
                let mut out = ChannelOutcome::failed("claude-stop-hook", "spool_unavailable");
                out.details = Some(json!({ "error": err }));
                return out;
            }
        };
        if let Err(err) = ensure_private_dir(&state.dir) {
            let mut out = ChannelOutcome::failed("claude-stop-hook", "spool_unavailable");
            out.details = Some(json!({ "error": err.to_string() }));
            return out;
        }

        let letter_id = ctx
            .letter_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| ctx.mail_ids.first().cloned())
            .unwrap_or_else(generate_uuid_v4_like);

        let entry = json!({
            "id": letter_id,
            "text": ctx.payload,
            "enqueuedAt": now_ms(),
        });
        if ctx.is_cancelled() {
            return ChannelOutcome::failed("claude-stop-hook", "cancelled");
        }
        if let Err(err) = append_private_line(&state.spool_path, &format!("{entry}\n")) {
            let mut out = ChannelOutcome::failed("claude-stop-hook", "spool_unavailable");
            out.details = Some(json!({ "error": err.to_string() }));
            return out;
        }

        let started = Instant::now();
        let timeout = Duration::from_millis(p.ack_timeout_ms);
        let poll_interval = Duration::from_millis(p.poll_ms);

        loop {
            if let Some(ack) = find_block_ack(&state.log_path, &letter_id) {
                return ChannelOutcome::delivered(
                    "claude-stop-hook",
                    Some(json!({
                        "id": letter_id,
                        "chain": ack.get("chain").cloned().unwrap_or(Value::Null),
                        "ackMs": started.elapsed().as_millis() as u64,
                        "logPath": state.log_path.to_string_lossy(),
                        "spoolPath": state.spool_path.to_string_lossy(),
                    })),
                );
            }
            if ctx.is_cancelled() {
                break;
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                break;
            }
            let remaining = timeout.saturating_sub(elapsed);
            thread::sleep(poll_interval.min(remaining));
        }

        // Per C1430 & C1431 #8: on ack timeout, keep the spool entry intact and return
        // `uncertain` (legacy `unknown`); dispatcher switches channels and cleans up sibling
        // spools (`cleanupSiblingSpools`) if another channel succeeds.
        let mut out = ChannelOutcome::uncertain("claude-stop-hook", "ack_timeout");
        out.ack = Some(json!({
            "id": letter_id,
            "spoolPath": state.spool_path.to_string_lossy(),
            "logPath": state.log_path.to_string_lossy(),
        }));
        out
    }

    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        detect_idle(ctx)
    }

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let launch_path = ctx.launch_path.as_deref().unwrap_or("panel");
        let seat_raw = ctx
            .seat
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| ctx.role.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| ctx.terminal.as_deref().filter(|s| !s.trim().is_empty()));
        inject_for_launch_with_context(
            seat_raw,
            ctx.project_root.as_deref(),
            launch_path,
            &ctx.params,
            &ctx.env,
        )
        .map(Some)
    }
}
