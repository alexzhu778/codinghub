//! `m1d`: 1:1 port of `scripts/mail/channels/watch.mjs`.
//!
//! JS exports mirrored:
//! - `meta` → [`WatchChannel::meta`] + [`param_specs`]
//! - `validateParams` → [`WatchParams::from_params`] / `MailChannel::validate_params`
//! - `resolveWatchDir` → [`resolve_watch_dir`]
//! - `statePaths` → [`state_paths`] / [`WatchPaths`]
//! - `resolveState` → [`resolve_state`]
//! - `probe` → `MailChannel::probe`
//! - `deliver` → `MailChannel::deliver`
//! - `idle` → `MailChannel::idle`
//! - `inject` → `MailChannel::inject` + [`inject_for`]
//! - `buildRearmInstruction` → [`build_rearm_instruction`]
//!
//! Protocol (identical to JS): the seat-side one-shot watcher
//! (`assets/watch-once.mjs`) polls `<watchDir>/signal.log`; this channel
//! appends `NEWMAIL <id> <text>\n` and waits for the watcher to write
//! `{event:"fired", id}` to `watch.ack.jsonl` (or an ext.log `sent` record).
//!
//! `C1430` / legacy `unknown` no-ack rule (contract erratum 22): on ack
//! timeout the appended line is left in place, ack is re-checked once, and the
//! outcome is `uncertain` (`unknown`). Dispatcher waits full `ackTimeoutMs`,
//! then falls through to the next channel while holding the lock
//! (`cleanupSiblingSpools` clears leftovers after another channel succeeds).

use crate::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelParamSpec, ChannelProbe, MailChannel,
    ParamType,
};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const BLOCK: &str = "m1d";
pub const JS_SOURCE: &str = "scripts/mail/channels/watch.mjs";
pub const ASSET_NAME: &str = "watch-once.sh";

// ---------------------------------------------------------------------------
// Shared `m1d` helpers (used by the sibling channel modules in this block).
// ---------------------------------------------------------------------------

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `randomUUID()`-equivalent unique id with no whitespace (splitmix64 over
/// time ^ pid ^ counter). Uniqueness within a process is guaranteed by the
/// monotonic counter; across processes by pid + nanosecond time.
/// JS `watch` falls back to `randomUUID()`; shape differences are invisible
/// to the peer (ids are opaque strings compared by equality only).
pub fn gen_unique_id() -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut z = nanos ^ ((std::process::id() as u64) << 32) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // splitmix64 finalizer
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let hi = (z >> 32) as u32;
    let lo = z as u32;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        hi,
        (lo >> 16) & 0xffff,
        lo & 0xffff,
        (z >> 48) & 0xffff,
        ((z & 0xffff_ffff_ffff) ^ ((n & 0xfff) << 40))
    )
}

/// Wall-clock epoch milliseconds (injectable in tests via channel hooks).
pub fn now_ms_default() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `process.kill(pid, 0)` equivalent: alive iff kill succeeds or EPERM.
pub fn pid_alive_default(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// JS `safeSeatKey`: invalid runs → `_`, leading dots → `_`, dot runs → `_`;
/// empty result → `"default"`.
pub fn safe_seat_key(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_bad_run = false;
    for ch in value.trim().chars() {
        let ok = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        if ok {
            out.push(ch);
            in_bad_run = false;
        } else if !in_bad_run {
            out.push('_');
            in_bad_run = true;
        }
    }
    // leading dots → single '_'
    if let Some(rest) = strip_leading_dots(&out).map(|s| s.to_string()) {
        out = format!("_{rest}");
    }
    // dot runs (2+) → '_'
    let mut cleaned = String::with_capacity(out.len());
    let chars: Vec<char> = out.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '.' {
            let mut j = i;
            while j < chars.len() && chars[j] == '.' {
                j += 1;
            }
            if j - i >= 2 {
                cleaned.push('_');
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
        "default".to_string()
    } else {
        cleaned
    }
}

fn strip_leading_dots(s: &str) -> Option<&str> {
    let rest = s.strip_prefix('.')?;
    Some(rest.trim_start_matches('.'))
}

/// Seat key from ctx/params: explicit `seatKey` param wins, then
/// `ctx.seat` → `ctx.role` → `ctx.terminal` (`C1434` §二.6, `C1436`).
/// Fail-closed: when every source is empty/missing this returns
/// `Err("missing_seat_key")` — never a shared `"default"` directory.
pub fn seat_key_of(ctx: &ChannelContext, params: &Map<String, Value>) -> Result<String, String> {
    if let Some(v) = params.get("seatKey").and_then(Value::as_str)
        && !v.trim().is_empty()
    {
        return Ok(safe_seat_key(v));
    }
    for cand in [&ctx.seat, &ctx.role, &ctx.terminal] {
        if let Some(s) = cand.as_deref()
            && !s.trim().is_empty()
        {
            return Ok(safe_seat_key(s));
        }
    }
    Err("missing_seat_key".to_string())
}

/// Inject-time seat resolution shared by the four injecting channels:
/// params `seatKey` (via `seat_key`) → the `engine_seat` argument →
/// `ctx.seat` → `ctx.role` → `ctx.terminal`, fail-closed on all-empty.
pub fn seat_key_for_inject(
    engine_seat: Option<&str>,
    ctx: &ChannelContext,
    params: &Map<String, Value>,
    seat_key_param: Option<String>,
) -> Result<String, String> {
    if let Some(s) = seat_key_param
        && !s.trim().is_empty()
    {
        return Ok(safe_seat_key(&s));
    }
    if let Some(s) = engine_seat
        && !s.trim().is_empty()
    {
        return Ok(safe_seat_key(s));
    }
    seat_key_of(ctx, params)
}

/// Project root from params (`projectRoot`) → `ctx.project_root`.
pub fn project_root_of(ctx: &ChannelContext, params: &Map<String, Value>) -> Option<PathBuf> {
    if let Some(v) = params.get("projectRoot").and_then(Value::as_str)
        && !v.trim().is_empty()
    {
        return Some(PathBuf::from(v));
    }
    ctx.project_root.clone()
}

/// Env lookup: injected `ctx.env` first, then the process environment
/// (JS reads `process.env`; injection keeps tests hermetic).
pub fn env_of(ctx: &ChannelContext, key: &str) -> Option<String> {
    if let Some(v) = ctx.env.get(key)
        && !v.is_empty()
    {
        return Some(v.clone());
    }
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// JS `ensurePrivateDir`: create (recursively) and chmod 0700 when newly made.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.exists();
    std::fs::create_dir_all(dir)?;
    if !existed {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// JS `appendFileSync(..., {mode: 0o600})` + chmod 0600 best-effort.
pub fn append_private_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(line.as_bytes())?;
    drop(f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// JS `writePrivateAtomic`: write `<file>.tmp-<pid>-<rand>` (0600) + rename.
pub fn write_private_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        path.display(),
        std::process::id(),
        gen_unique_id()
    ));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(content.as_bytes())?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// JS `readJsonFile`: parsed JSON object or null (missing/bad → None).
pub fn read_json_object(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    match v {
        Value::Object(_) => Some(v),
        _ => None,
    }
}

/// JS `readJsonLines`: JSONL objects, bad/blank lines skipped.
pub fn read_json_lines(path: &Path) -> Vec<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v.is_object()
        {
            out.push(v);
        }
    }
    out
}

pub fn json_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub fn json_i64(v: &Value, key: &str) -> Option<i64> {
    v.get(key)
        .and_then(Value::as_i64)
        .or_else(|| v.get(key).and_then(Value::as_f64).map(|f| f as i64))
}

pub fn json_id(v: &Value) -> Option<String> {
    match v.get("id") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// JS `toEpochMs`: number → ms; string → Date.parse (RFC3339 covered; a few
/// common fallbacks added). Returns None when unparseable.
pub fn to_epoch_ms(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => parse_epoch_ms_str(s.trim()),
        _ => None,
    }
}

pub fn parse_epoch_ms_str(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() {
        return Some(n);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt.and_utc().timestamp_millis());
        }
    }
    None
}

/// C1425 retraction outcome.
#[derive(Debug, Clone, PartialEq)]
pub enum Retract {
    /// Entry removed and verified absent afterwards.
    Removed,
    /// Entry was not present (peer may have taken the whole spool, or never landed).
    Absent,
    /// Removal attempted but could not be verified / IO failed.
    Failed(String),
}

fn line_matches_json_id(line: &str, id: &str) -> bool {
    if let Ok(v) = serde_json::from_str::<Value>(line)
        && v.is_object()
    {
        return json_id(&v).as_deref() == Some(id);
    }
    false
}

fn line_matches_signal_id(line: &str, id: &str) -> bool {
    let mut it = line.split_whitespace();
    it.next() == Some("NEWMAIL") && it.next() == Some(id)
}

/// Remove every line whose JSON `id` equals `id` (atomic rewrite), then verify.
pub fn retract_jsonl_by_id(path: &Path, id: &str) -> Retract {
    retract_lines(path, id, line_matches_json_id)
}

/// Remove the `NEWMAIL <id> ...` line from `signal.log` (atomic rewrite), then verify.
pub fn retract_signal_line(path: &Path, id: &str) -> Retract {
    retract_lines(path, id, line_matches_signal_id)
}

fn retract_lines<F: Fn(&str, &str) -> bool>(path: &Path, id: &str, matches: F) -> Retract {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Retract::Absent,
        Err(e) => return Retract::Failed(format!("read_failed: {e}")),
    };
    let mut kept: Vec<&str> = Vec::new();
    let mut removed_any = false;
    for line in text.split('\n') {
        if !line.is_empty() && matches(line, id) {
            removed_any = true;
            continue;
        }
        kept.push(line);
    }
    if !removed_any {
        return Retract::Absent;
    }
    // `split('\n')` leaves a trailing "" for files ending in '\n'; joining the
    // kept segments with '\n' reproduces the original bytes minus removed lines.
    let rewritten = kept.join("\n");
    if let Err(e) = write_private_atomic(path, &rewritten) {
        return Retract::Failed(format!("rewrite_failed: {e}"));
    }
    // Verify removal by re-reading.
    match std::fs::read_to_string(path) {
        Ok(after) => {
            let still = after.split('\n').any(|l| !l.is_empty() && matches(l, id));
            if still {
                Retract::Failed("retract_unverified".to_string())
            } else {
                Retract::Removed
            }
        }
        Err(e) => Retract::Failed(format!("verify_read_failed: {e}")),
    }
}

/// True when any complete-or-final line of `path` is a JSONL record with this id.
pub fn jsonl_contains_id(path: &Path, id: &str) -> bool {
    match std::fs::read_to_string(path) {
        Ok(text) => text.split('\n').any(|l| line_matches_json_id(l, id)),
        Err(_) => false,
    }
}

/// 0-based index of the `NEWMAIL <id>` line among complete lines, if present.
pub fn signal_line_index(path: &Path, id: &str) -> Option<usize> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut parts: Vec<&str> = text.split('\n').collect();
    parts.pop(); // drop trailing partial segment (watch-once semantics)
    parts.iter().position(|l| line_matches_signal_id(l, id))
}

pub fn sleep_ms(ms: u64) {
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// Poll `check` until truthy or `timeout_ms` elapses (polling at `poll_ms`).
/// Returns the first truthy value, or None on timeout.
pub fn wait_until_ms<T, F: FnMut() -> Option<T>>(
    mut check: F,
    timeout_ms: u64,
    poll_ms: u64,
) -> Option<T> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        if let Some(v) = check() {
            return Some(v);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let remaining = (deadline - now).as_millis() as u64;
        sleep_ms(poll_ms.min(remaining).max(1));
    }
}

/// Asset readability (JS `assetReady` = `accessSync(R_OK)` approximation).
pub fn asset_readable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => {
            if !m.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if m.permissions().mode() & 0o444 == 0 {
                    return false;
                }
            }
            std::fs::File::open(path).is_ok()
        }
        Err(_) => false,
    }
}

/// Asset executability (JS `assetExecutable` = `accessSync(X_OK)`).
pub fn asset_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => {
            if !m.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                m.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        Err(_) => false,
    }
}

/// Unified channel-asset resolver shared by watch / ext-inbox /
/// opencode-plugin / editor (`C1436` #2). Lookup order mirrors
/// `codinghub-engines`' `engines.json` resolution: explicit `assetPath`
/// param → install dir (`codinghub_engines::resolve_scripts_dir`, which
/// covers the manifest / exe-ancestor `share/` / XDG-data / `~/.local/share`
/// install locations) → project root
/// (`<projectRoot>/scripts/mail/channels/assets/<name>`).
///
/// There is deliberately NO cwd walk-up and NO bare-relative fallback:
/// the returned path is always absolute, so a missing asset surfaces as
/// the caller's `*_missing` rejection instead of a cwd-dependent hit.
pub fn resolve_asset_path(
    ctx: &ChannelContext,
    params: &Map<String, Value>,
    asset_name: &str,
) -> PathBuf {
    if let Some(v) = params.get("assetPath").and_then(Value::as_str) {
        let t = v.trim();
        if !t.is_empty() {
            return absolutize(Path::new(t));
        }
    }
    if let Some(ref p) = ctx.asset_path
        && !p.as_os_str().is_empty()
    {
        return absolutize(p);
    }
    if let Some(v) = ctx.extra.get("assetPath").and_then(Value::as_str) {
        let t = v.trim();
        if !t.is_empty() {
            return absolutize(Path::new(t));
        }
    }
    if let Some(scripts_dir) = env_of(ctx, "CODINGHUB_SCRIPTS_DIR") {
        let cand = absolutize(&Path::new(&scripts_dir).join("mail/channels/assets").join(asset_name));
        if cand.exists() {
            return cand;
        }
    }
    let install_cand = codinghub_engines::resolve_scripts_dir(None, None, None)
        .map(|scripts| absolutize(&scripts.join("mail/channels/assets").join(asset_name)));
    if let Some(cand) = &install_cand
        && cand.exists()
    {
        return cand.clone();
    }
    if let Some(root) = project_root_of(ctx, params) {
        let cand = absolutize(&root.join("scripts/mail/channels/assets").join(asset_name));
        if cand.exists() {
            return cand;
        }
        return cand;
    }
    if let Some(cand) = install_cand {
        return cand;
    }
    absolutize(&Path::new("scripts/mail/channels/assets").join(asset_name))
}

/// `resolvePath()` equivalent: make absolute against cwd, lexically normalised
/// (delegates to `codinghub_project::path_util::lexical_resolve`).
pub fn absolutize(p: &Path) -> PathBuf {
    codinghub_project::path_util::lexical_resolve(p)
}

pub fn normalize_path(p: &Path) -> PathBuf {
    codinghub_project::path_util::lexical_resolve_with_cwd(p, Path::new("/"))
}

// --- strict param validation (shared by watch / ext-inbox / plugin / editor) ---

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamKind {
    Bool,
    Num { min: f64, max: f64 },
    Str,
    StrEnum(&'static [&'static str]),
    StrRegex,
    StrArray,
}

#[derive(Debug, Clone, Copy)]
pub struct ParamDef {
    pub key: &'static str,
    pub kind: ParamKind,
}

/// JS `validateParams` core: unknown keys (outside control keys), type errors,
/// numeric bounds and enum violations are all errors — never silent defaults.
/// Returns the joined JS-style error strings (`key: …`).
pub fn validate_params_strict(
    params: &Map<String, Value>,
    defs: &[ParamDef],
    control_keys: &[&str],
) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    for (key, value) in params.iter() {
        let def = defs.iter().find(|d| d.key == key);
        let def = match def {
            Some(d) => d,
            None => {
                if control_keys.contains(&key.as_str()) {
                    validate_control_param(key, value, &mut errors);
                } else {
                    errors.push(format!("{key}: unknown parameter"));
                }
                continue;
            }
        };
        match def.kind {
            ParamKind::Bool => {
                if !value.is_boolean() {
                    errors.push(format!("{key}: expected boolean"));
                }
            }
            ParamKind::Num { min, max } => match value.as_f64() {
                Some(f) if f.is_finite() && value.is_number() => {
                    if f < min {
                        errors.push(format!("{key}: below minimum {}", fmt_num(min)));
                    } else if f > max {
                        errors.push(format!("{key}: above maximum {}", fmt_num(max)));
                    }
                }
                _ => errors.push(format!("{key}: expected number")),
            },
            ParamKind::Str => {
                if !value.is_string() {
                    errors.push(format!("{key}: expected string"));
                }
            }
            ParamKind::StrEnum(allowed) => match value.as_str() {
                Some(s) => {
                    if !allowed.contains(&s) {
                        let list: Vec<String> =
                            allowed.iter().map(|a| format!("\"{a}\"")).collect();
                        errors.push(format!("{key}: expected one of {}", list.join(" / ")));
                    }
                }
                None => errors.push(format!("{key}: expected string")),
            },
            ParamKind::StrRegex => match value.as_str() {
                Some(s) => {
                    if regex::Regex::new(s).is_err() {
                        errors.push(format!("{key}: invalid regular expression"));
                    }
                }
                None => errors.push(format!("{key}: expected string")),
            },
            ParamKind::StrArray => match value.as_array() {
                Some(arr) => {
                    if arr.iter().any(|i| !i.is_string()) {
                        errors.push(format!("{key}: expected array of strings"));
                    }
                }
                None => errors.push(format!("{key}: expected array")),
            },
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn validate_control_param(key: &str, value: &Value, errors: &mut Vec<String>) {
    if key == "support" {
        match value.as_str() {
            Some("yes") | Some("no") => {}
            _ => errors.push("support: expected \"yes\" or \"no\"".to_string()),
        }
        return;
    }
    if !value.is_string() {
        errors.push(format!("{key}: expected string"));
    }
}

fn fmt_num(f: f64) -> String {
    if f == f.trunc() && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

pub fn param_bool(params: &Map<String, Value>, key: &str, default: bool) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn param_u64(params: &Map<String, Value>, key: &str, default: u64) -> u64 {
    match params.get(key) {
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_f64().map(|f| if f > 0.0 { f as u64 } else { 0 }))
            .unwrap_or(default),
        None => default,
    }
}

pub fn param_string(params: &Map<String, Value>, key: &str, default: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| default.to_string())
}

pub fn param_string_list(params: &Map<String, Value>, key: &str) -> Vec<String> {
    match params.get(key).and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        None => Vec::new(),
    }
}

pub fn control_str(params: &Map<String, Value>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
}

/// JS `singleLine`: collapse CR/LF runs to one space, trim.
pub fn single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(ch);
            in_run = false;
        }
    }
    out.trim().to_string()
}

/// JS watch `safeId`: trim, whitespace runs → `_`; empty → None.
/// Unlike the other channels' receipt ids, watch does NOT strip
/// leading/trailing `_` (`C1436` #3) — `_abc_` stays `_abc_`.
pub fn safe_id(value: Option<&str>) -> Option<String> {
    let v = value?;
    let mut out = String::new();
    let mut last_ws = false;
    for ch in v.trim().chars() {
        if ch.is_whitespace() {
            if !last_ws {
                out.push('_');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Payload kind string from explicit required `ctx.payload_kind` (`C1431`).
pub fn payload_kind(ctx: &ChannelContext) -> &'static str {
    ctx.payload_kind.as_str()
}

/// Letter (receipt) id: ONLY `ctx.letter_id` (`C1436` #3). Callers that
/// need a receipt id fall back to a fresh `gen_unique_id()` when this is
/// `None` — never to `ctx.notification_id` or `ctx.mail_ids[0]`.
pub fn letter_id_of(ctx: &ChannelContext) -> Option<String> {
    ctx.letter_id
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Shell-quote via JSON string (JS `shellQuote`).
pub fn shell_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

// --- external command runner with timeout (shared by editor / pty backends) ---

pub struct CmdOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run a command with a hard timeout; on expiry the child is killed.
/// Returns None when the program cannot be spawned at all.
pub fn run_with_timeout(program: &Path, args: &[String], timeout_ms: u64) -> Option<CmdOutput> {
    use std::io::Read;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(p) = &mut out_pipe {
            let _ = p.read_to_string(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(p) = &mut err_pipe {
            let _ = p.read_to_string(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let status: Option<std::process::ExitStatus> = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    match status {
        Some(s) => Some(CmdOutput {
            status: s.code().unwrap_or(1),
            stdout,
            stderr,
        }),
        None => Some(CmdOutput {
            status: -1,
            stdout,
            stderr,
        }),
    }
}

/// `hc` binary resolution, delegating to `m1b` `crate::hc::resolve_hc_bin`
/// (`$HC_BIN`, then `hc` on PATH, then `~/.local/bin/hc`, then
/// `~/.local/bin/herdr-core`) — no duplicate ad-hoc lookup here.
pub fn resolve_hc_bin() -> Option<PathBuf> {
    crate::hc::resolve_hc_bin()
}

// ---------------------------------------------------------------------------
// watch channel
// ---------------------------------------------------------------------------

pub const PARAM_DEFS: &[ParamDef] = &[
    ParamDef {
        key: "enabled",
        kind: ParamKind::Bool,
    },
    ParamDef {
        key: "ackTimeoutMs",
        kind: ParamKind::Num {
            min: 200.0,
            max: 60000.0,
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
        key: "heartbeatStaleMs",
        kind: ParamKind::Num {
            min: 1000.0,
            max: 600000.0,
        },
    },
    ParamDef {
        key: "notifyPattern",
        kind: ParamKind::StrRegex,
    },
    ParamDef {
        key: "watchDir",
        kind: ParamKind::Str,
    },
];
pub const CONTROL_PARAM_KEYS: &[&str] = &["support", "assetPath", "seatKey", "projectRoot"];
pub const LAUNCH_PATHS: &[&str] = &["panel", "revive", "rotate"];

/// JS `meta.params` as typed specs (for the m1e dispatcher / config UI).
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
        ("ackTimeoutMs", num(200.0, 60000.0, 5000.0)),
        ("visibleTimeoutMs", num(500.0, 60000.0, 10000.0)),
        ("pollMs", num(20.0, 2000.0, 100.0)),
        ("heartbeatStaleMs", num(1000.0, 600000.0, 30000.0)),
        ("notifyPattern", s("^NEWMAIL")),
        ("watchDir", s("")),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct WatchParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub poll_ms: u64,
    pub heartbeat_stale_ms: u64,
    pub notify_pattern: String,
    pub watch_dir: String,
    pub asset_path: Option<String>,
    pub seat_key: Option<String>,
    pub project_root: Option<String>,
    pub support: Option<String>,
}

impl WatchParams {
    /// JS `validateParams` + normalization (defaults filled, strict errors).
    pub fn from_params(params: &Map<String, Value>) -> Result<Self, String> {
        validate_params_strict(params, PARAM_DEFS, CONTROL_PARAM_KEYS)?;
        Ok(Self {
            enabled: param_bool(params, "enabled", true),
            ack_timeout_ms: param_u64(params, "ackTimeoutMs", 5000),
            visible_timeout_ms: param_u64(params, "visibleTimeoutMs", 10000),
            poll_ms: param_u64(params, "pollMs", 100),
            heartbeat_stale_ms: param_u64(params, "heartbeatStaleMs", 30000),
            notify_pattern: param_string(params, "notifyPattern", "^NEWMAIL"),
            watch_dir: param_string(params, "watchDir", ""),
            asset_path: control_str(params, "assetPath"),
            seat_key: control_str(params, "seatKey"),
            project_root: control_str(params, "projectRoot"),
            support: control_str(params, "support"),
        })
    }
}

/// JS `statePaths(dir)`.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchPaths {
    pub dir: PathBuf,
    pub pid_path: PathBuf,
    pub state_path: PathBuf,
    pub signal_path: PathBuf,
    pub ack_path: PathBuf,
    pub idle_path: PathBuf,
    pub ext_log_path: PathBuf,
}

pub fn state_paths(dir: &Path) -> WatchPaths {
    WatchPaths {
        dir: dir.to_path_buf(),
        pid_path: dir.join("watch.pid"),
        state_path: dir.join("watch.state.json"),
        signal_path: dir.join("signal.log"),
        ack_path: dir.join("watch.ack.jsonl"),
        idle_path: dir.join("idle.json"),
        ext_log_path: dir.join("ext.log"),
    }
}

/// JS `resolveWatchDir`.
pub fn resolve_watch_dir(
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
        return pr.join("work/runtime/mail-watch").join(seat_key);
    }
    if let Some(xdg) = xdg_runtime_dir
        && !xdg.trim().is_empty()
    {
        return Path::new(xdg.trim()).join("codinghub-watch").join(seat_key);
    }
    std::env::temp_dir()
        .join(format!("codinghub-watch-{}", current_uid()))
        .join(seat_key)
}

#[derive(Debug, Clone, PartialEq)]
pub struct WatchState {
    pub seat_key: String,
    pub paths: WatchPaths,
}

/// JS `resolveState(ctx, member, params)` (`member` seat comes from `ctx.seat`).
pub fn resolve_state(
    ctx: &ChannelContext,
    params: &Map<String, Value>,
) -> Result<WatchState, String> {
    let p = WatchParams::from_params(params)?;
    let seat_key = match &p.seat_key {
        Some(s) => safe_seat_key(s),
        None => seat_key_of(ctx, params)?,
    };
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_watch_dir(&p.watch_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    Ok(WatchState {
        seat_key,
        paths: state_paths(&dir),
    })
}

type PidAliveFn = std::sync::Arc<dyn Fn(i64) -> bool + Send + Sync>;
type NowFn = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Debug, Clone)]
struct ArmedAssessment {
    armed: bool,
    reason: Option<&'static str>,
    pid: Option<i64>,
    state: Option<Value>,
    heartbeat_age_ms: Option<i64>,
}

/// Watch channel (`scripts/mail/channels/watch.mjs`).
pub struct WatchChannel {
    pid_alive: PidAliveFn,
    now_ms: NowFn,
}

impl Default for WatchChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchChannel {
    pub fn new() -> Self {
        Self {
            pid_alive: std::sync::Arc::new(pid_alive_default),
            now_ms: std::sync::Arc::new(now_ms_default),
        }
    }

    /// Test / host injection for pid-liveness and clock (JS `ctx.isPidAlive`).
    pub fn with_hooks(pid_alive: PidAliveFn, now_ms: NowFn) -> Self {
        Self { pid_alive, now_ms }
    }

    fn is_pid_alive(&self, pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        (self.pid_alive)(pid)
    }

    /// JS `assessArmed`: state + pid alive + heartbeat fresh.
    fn assess_armed(&self, paths: &WatchPaths, p: &WatchParams) -> ArmedAssessment {
        let state = read_json_object(&paths.state_path);
        let pid_from_state = state
            .as_ref()
            .and_then(|s| json_i64(s, "pid"))
            .filter(|v| *v > 0);
        let pid = pid_from_state.or_else(|| read_pid_file(&paths.pid_path));
        let pid = match pid {
            Some(pid) => pid,
            None => {
                return ArmedAssessment {
                    armed: false,
                    reason: Some("watch_not_armed"),
                    pid: None,
                    state,
                    heartbeat_age_ms: None,
                };
            }
        };
        if !self.is_pid_alive(pid) {
            return ArmedAssessment {
                armed: false,
                reason: Some("watch_not_armed"),
                pid: Some(pid),
                state,
                heartbeat_age_ms: None,
            };
        }
        let state = match state {
            Some(s) => s,
            None => {
                // pid alive but state file missing: cannot confirm heartbeat/cursor.
                return ArmedAssessment {
                    armed: false,
                    reason: Some("watch_not_armed"),
                    pid: Some(pid),
                    state: None,
                    heartbeat_age_ms: None,
                };
            }
        };
        let hb_value = state
            .get("heartbeatAt")
            .or_else(|| state.get("heartbeat"))
            .or_else(|| state.get("updatedAt"));
        let heartbeat_ms = hb_value.and_then(to_epoch_ms);
        let heartbeat_ms = match heartbeat_ms {
            Some(h) => h,
            None => {
                return ArmedAssessment {
                    armed: false,
                    reason: Some("watch_stale"),
                    pid: Some(pid),
                    state: Some(state),
                    heartbeat_age_ms: None,
                };
            }
        };
        let age = (self.now_ms)() - heartbeat_ms;
        if age > p.heartbeat_stale_ms as i64 {
            return ArmedAssessment {
                armed: false,
                reason: Some("watch_stale"),
                pid: Some(pid),
                state: Some(state),
                heartbeat_age_ms: Some(age),
            };
        }
        ArmedAssessment {
            armed: true,
            reason: None,
            pid: Some(pid),
            state: Some(state),
            heartbeat_age_ms: Some(age),
        }
    }

    fn find_fired_ack(&self, paths: &WatchPaths, id: &str) -> Option<Value> {
        for rec in read_json_lines(&paths.ack_path) {
            if json_str(&rec, "event") != Some("fired") {
                continue;
            }
            if json_id(&rec).as_deref() == Some(id) {
                return Some(rec);
            }
        }
        None
    }

    fn find_ext_forward_ack(&self, paths: &WatchPaths, id: &str) -> Option<Value> {
        for rec in read_json_lines(&paths.ext_log_path) {
            if json_str(&rec, "ev") != Some("sent") {
                continue;
            }
            if json_id(&rec).as_deref() != Some(id) {
                continue;
            }
            if rec.get("ok") == Some(&Value::Bool(false)) {
                return None;
            }
            return Some(rec);
        }
        None
    }

    fn find_ack(&self, paths: &WatchPaths, id: &str) -> Option<Value> {
        self.find_fired_ack(paths, id)
            .or_else(|| self.find_ext_forward_ack(paths, id))
    }
}

fn read_pid_file(path: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(path).ok()?;
    let pid: i64 = text.trim().parse().ok()?;
    if pid > 0 { Some(pid) } else { None }
}

fn last_agent_event(ext_log_path: &Path) -> Option<String> {
    let records = read_json_lines(ext_log_path);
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

impl MailChannel for WatchChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "watch",
            needs: &[],
        }
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        WatchParams::from_params(params).map(|_| ())
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match WatchParams::from_params(&ctx.params) {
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
                reason: Some("watch_asset_missing".to_string()),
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
        let a = self.assess_armed(&st.paths, &p);
        if !a.armed {
            return ChannelProbe {
                available: false,
                reason: Some(a.reason.unwrap_or("watch_not_armed").to_string()),
                details: Some(json!({
                    "pid": a.pid,
                    "heartbeatAgeMs": a.heartbeat_age_ms,
                    "watchDir": st.paths.dir.display().to_string(),
                    "assetPath": asset_path.display().to_string(),
                })),
            };
        }
        let armed_at = a.state.as_ref().and_then(|s| s.get("armedAt")).cloned();
        ChannelProbe {
            available: true,
            reason: None,
            details: Some(json!({
                "pid": a.pid,
                "armedAt": armed_at,
                "heartbeatAgeMs": a.heartbeat_age_ms,
                "watchDir": st.paths.dir.display().to_string(),
                "assetPath": asset_path.display().to_string(),
            })),
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        let fail = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "watch".to_string(),
            delivered: false,
            uncertain: false,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };
        let uncertain = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "watch".to_string(),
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
        let p = match WatchParams::from_params(&ctx.params) {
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
            Err(e) => return fail("watch_dir_unavailable", Some(json!({"error": e}))),
        };
        let paths = &st.paths;
        let assessment = self.assess_armed(paths, &p);
        if !assessment.armed {
            return fail(
                assessment.reason.unwrap_or("watch_not_armed"),
                Some(json!({"watchDir": paths.dir.display().to_string()})),
            );
        }

        let id = safe_id(letter_id_of(ctx).as_deref()).unwrap_or_else(gen_unique_id);
        let line = format!("NEWMAIL {id} {}", single_line(&ctx.payload));
        if let Err(e) = ensure_private_dir(&paths.dir) {
            return fail("signal_write_failed", Some(json!({"error": e.to_string()})));
        }
        if ctx.is_cancelled() {
            return fail("cancelled", None);
        }
        if let Err(e) = append_private_line(&paths.signal_path, &format!("{line}\n")) {
            // C1436 #6 / legacy JS: signal write failure is a definite
            // rejection (`signal_write_failed`), never `uncertain`.
            return fail(
                "signal_write_failed",
                Some(json!({"error": e.to_string(), "id": id})),
            );
        }
        // C1436 #6: the ack deadline starts only after the write completes.
        let started = Instant::now();

        let deadline = started + Duration::from_millis(p.ack_timeout_ms);
        loop {
            if let Some(ack) = self.find_ack(paths, &id) {
                let pid = json_i64(&ack, "pid").unwrap_or_else(|| assessment.pid.unwrap_or(0));
                let ack_ms = started.elapsed().as_millis() as i64;
                return ChannelOutcome::delivered(
                    "watch",
                    Some(json!({"id": id, "ackMs": ack_ms, "pid": pid})),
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
            sleep_ms(p.poll_ms.min(remaining).max(1));
        }

        // C1430 / legacy dispatch.mjs:833-899: no ack within `ackTimeoutMs`
        // returns `unknown` (`uncertain=true`). Do NOT retract — dispatcher
        // falls through to the next channel while holding the lock, and
        // `cleanupSiblingSpools` clears leftovers once another channel succeeds.
        if let Some(ack) = self.find_ack(paths, &id) {
            let pid = json_i64(&ack, "pid").unwrap_or_else(|| assessment.pid.unwrap_or(0));
            let ack_ms = started.elapsed().as_millis() as i64;
            return ChannelOutcome::delivered(
                "watch",
                Some(json!({"id": id, "ackMs": ack_ms, "pid": pid})),
            );
        }
        uncertain(
            "ack_timeout",
            Some(json!({"id": id, "signalPath": paths.signal_path.display().to_string()})),
        )
    }

    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        let p = match WatchParams::from_params(&ctx.params) {
            Ok(p) => p,
            Err(_) => return Some(false),
        };
        let st = match resolve_state(ctx, &ctx.params) {
            Ok(s) => s,
            Err(_) => return Some(false),
        };
        let paths = &st.paths;
        if let Some(report) = read_json_object(&paths.idle_path) {
            if let Some(b) = report.get("idle").and_then(Value::as_bool) {
                return Some(b);
            }
            if let Some(b) = report.get("busy").and_then(Value::as_bool) {
                return Some(!b);
            }
            match json_str(&report, "lastEvent") {
                Some("agent_end") => return Some(true),
                Some("agent_start") => return Some(false),
                _ => {}
            }
        }
        match last_agent_event(&paths.ext_log_path).as_deref() {
            Some("agent_end") => return Some(true),
            Some("agent_start") => return Some(false),
            _ => {}
        }
        let a = self.assess_armed(paths, &p);
        if a.armed {
            return Some(true);
        }
        Some(false)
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

/// JS `inject(engine, launchPath, params)`: three launch paths share one
/// watchDir + watcher asset env. `ctx` supplies project root / env context.
pub fn inject_for(
    engine_seat: Option<&str>,
    launch_path: &str,
    params: &Map<String, Value>,
    ctx: &ChannelContext,
) -> Result<Value, String> {
    if !LAUNCH_PATHS.contains(&launch_path) {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = WatchParams::from_params(params)?;
    let seat_key = seat_key_for_inject(engine_seat, ctx, params, p.seat_key.clone())?;
    let pr = match &p.project_root {
        Some(s) => Some(PathBuf::from(s)),
        None => project_root_of(ctx, params),
    };
    let xdg = env_of(ctx, "XDG_RUNTIME_DIR");
    let dir = resolve_watch_dir(&p.watch_dir, pr.as_deref(), &seat_key, xdg.as_deref());
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let asset_path = resolve_asset_path(ctx, params, ASSET_NAME);
    if !asset_readable(&asset_path) {
        return Err("watch_asset_missing".to_string());
    }
    Ok(json!({
        "argv": [],
        "env": {
            "CODINGHUB_WATCH_DIR": dir.display().to_string(),
            "CODINGHUB_WATCH_SCRIPT": asset_path.display().to_string(),
            "CODINGHUB_WATCH_NOTIFY_PATTERN": p.notify_pattern,
        },
        "files": [],
    }))
}

/// JS `buildRearmInstruction(engine, watchDir, params)`.
pub fn build_rearm_instruction(
    engine: &str,
    watch_dir: &Path,
    params: &Map<String, Value>,
) -> Result<String, String> {
    let p = WatchParams::from_params(params)?;
    let dir = if !watch_dir.as_os_str().is_empty() {
        absolutize(watch_dir)
    } else if !p.watch_dir.trim().is_empty() {
        absolutize(Path::new(p.watch_dir.trim()))
    } else {
        return Err("missing_watch_dir".to_string());
    };
    // Asset path MUST be absolute and resolved through the exact same
    // unified `resolve_asset_path` helper as deliver/probe/inject
    // (`C1436` #1/#2) — never a bare relative path.
    let mut asset_ctx = ChannelContext::new(
        engine.to_string(),
        crate::channel::PayloadKind::MailNotify,
        String::new(),
    );
    asset_ctx.params = params.clone();
    if let Some(pr) = &p.project_root {
        asset_ctx.project_root = Some(PathBuf::from(pr));
    }
    let asset = resolve_asset_path(&asset_ctx, params, ASSET_NAME);
    debug_assert!(asset.is_absolute(), "rearm asset path must be absolute");
    let command = format!(
        "CODINGHUB_WATCH_DIR={} {}",
        shell_quote(&dir.display().to_string()),
        shell_quote(&asset.display().to_string())
    );
    let name = engine.to_lowercase();
    let mut lines: Vec<String> = Vec::new();
    if name.contains("omp") {
        lines.push("[读信即续挂] 立刻用 bash 工具后台挂起一次性守望（幂等：已在运行会自动退出，绝不堆积）：".to_string());
        lines.push(format!("命令：{command}"));
        lines.push(format!(
            "参数：notify=\"{}\", timeout: 0（后台运行，不要等待结束）。",
            p.notify_pattern
        ));
    } else if name.contains("agy") {
        lines.push("[读信即续挂] 立刻用后台运行工具（run_command，必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步不等待）挂起一次性守望（幂等：已在运行会自动退出）：".to_string());
        lines.push(format!("命令：{command}"));
        lines.push("守望输出首行以 NEWMAIL 开头即唤醒；务必传 IsDaemon=true（否则 agy 不会发 OSC 7501 done，导致 herdr/Ovis 长期误判 working）；收到唤醒后立刻读信，并按本次提示再次续挂。".to_string());
    } else {
        lines.push("[读信即续挂] 若等信守望未在运行，请立刻后台挂起一次性守望（幂等：已在运行会自动退出）：".to_string());
        lines.push(format!("命令：{command}"));
        lines.push(format!("守望输出匹配 /{}/ 即唤醒。", p.notify_pattern));
    }
    Ok(lines.join("\n"))
}
