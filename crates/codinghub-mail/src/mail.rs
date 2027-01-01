//! `m1a`: 1:1 port of `scripts/mail.mjs`.
//!
//! All caller-identity functions take `Option<&VerifiedCaller>` directly and
//! NEVER read `HC_TERMINAL_ID`, `CODINGHUB_SUBCLI_JOB`, or `/proc`.

use crate::protocol::{
    ParsedRoster, ProtocolMessageOpts, assert_test_write_allowed_path, assert_writable_root,
    atomic_write_file, build_protocol_message, clear_rotate_overlimit_seat, format_iso_ms,
    format_sv_minute, is_pid_alive, is_rotate_overlimit_v2_enabled, is_rotate_passable_letter,
    is_seat_hold_active_for_rotate, mark_rotate_require_delivered, now_ms, parse_roster,
    read_rotate_overlimit_state, render_system_prompt, sha256_hex, unique_tmp_path,
};
use codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller};
use codinghub_rpc_types::error::{CoreRpcError, codes};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

pub const BLOCK: &str = "m1a";
pub const JS_SOURCE: &str = "scripts/mail.mjs";

pub const MAIL_ID_RE: &str = r"^\d{13}-\d{6}-[A-Za-z0-9_-]+$";
pub const MAIL_LOG_VOLUME_SIZE: usize = 500;
pub const MAIL_LOG_LOCK_NAME: &str = ".mail-log.lock";
pub const MAIL_LOG_INDEX_NAME: &str = "INDEX.md";
pub const MAIL_LOG_INDEX_STATE_NAME: &str = ".mail-log-index.json";
pub const MAIL_LOG_LETTER_STATE_NAME: &str = ".letter-state.json";
pub const MAIL_LOG_LETTER_STATE_MAX: usize = 512;
pub const DEFAULT_TTL_MS: i64 = 24 * 60 * 60 * 1000;
pub const DELIVERED_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const FALLBACK_LOG_NAME: &str = "fallback.log";
pub const FALLBACK_TRAIL_MAX: usize = 24;
const FALLBACK_TRAIL_RECENT: usize = 8;

const TERMINAL_EVENTS: &[&str] = &[
    "read",
    "dead",
    "recalled",
    "superseded",
    "expired",
    "delivered",
];

const CLEARABLE_SESSION_HOLDS: &[&str] = &[
    "system_notify_failed",
    "system_notify_manual",
    "courier_hold",
    "no_input_box",
    "manual_clear",
];

pub fn is_valid_mail_id(id: &str) -> bool {
    let re = Regex::new(MAIL_ID_RE).expect("valid regex");
    re.is_match(id)
}

pub fn mail_ttl_ms(override_ms: Option<i64>) -> i64 {
    override_ms
        .filter(|&v| v > 0)
        .or_else(|| {
            std::env::var("MAIL_TTL_MS")
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|&v| v > 0)
        })
        .unwrap_or(DEFAULT_TTL_MS)
}

pub fn mail_log_volume_size(override_size: Option<usize>) -> usize {
    override_size
        .filter(|&v| v > 0)
        .or_else(|| {
            std::env::var("MAIL_LOG_VOLUME_SIZE")
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|&v| v > 0)
        })
        .unwrap_or(MAIL_LOG_VOLUME_SIZE)
}

pub fn normalize_native_id(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s == "—" || s == "?" { None } else { Some(s.to_string()) }
}

fn sanitize_role(raw: &str) -> String {
    let re = Regex::new(r"[^A-Za-z0-9_-]").expect("valid regex");
    let cleaned = re.replace_all(raw, "_");
    let trimmed = cleaned.trim_start_matches('_');
    let truncated: String = trimmed.chars().take(64).collect();
    if truncated.is_empty() {
        "unknown".to_string()
    } else {
        truncated
    }
}

fn pad6(n: u64) -> String {
    format!("{n:06}")
}

#[derive(Debug, Clone)]
pub struct MailPaths {
    pub dir: PathBuf,
    pub queue: PathBuf,
    pub delivered: PathBuf,
    pub dead: PathBuf,
    pub stash: PathBuf,
    pub log_dir: PathBuf,
}

pub fn mail_paths(root: &Path, role: &str) -> MailPaths {
    let dir = root.join("work").join("mail").join(role);
    MailPaths {
        queue: dir.join("queue"),
        delivered: dir.join("delivered"),
        dead: dir.join("dead"),
        stash: dir.join(".stash"),
        log_dir: dir.join("log"),
        dir,
    }
}

pub fn mail_log_dir(root: &Path, role: &str) -> PathBuf {
    mail_paths(root, role).log_dir
}

fn ensure_mail_office(root: &Path, role: &str) -> Result<MailPaths, std::io::Error> {
    let p = mail_paths(root, role);
    fs::create_dir_all(&p.queue)?;
    fs::create_dir_all(&p.delivered)?;
    fs::create_dir_all(&p.dead)?;
    fs::create_dir_all(&p.stash)?;
    Ok(p)
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
}

#[cfg(unix)]
fn file_ino(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| m.ino())
}

#[cfg(not(unix))]
fn file_ino(_path: &Path) -> Option<u64> {
    None
}

/// Per-acquisition random ownership token for the mail file locks.
/// Every successful acquire mints a fresh token (pid + timestamp +
/// process-local sequence + randomness when available), so release
/// paths can tell "my lock file" from a same-pid successor's lock
/// (another thread of this process, or a reused pid) — pid alone
/// cannot.
fn new_lock_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let mut buf = [0u8; 8];
    let rand_part = {
        use std::io::Read;
        match fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)) {
            Ok(()) => buf.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            Err(_) => format!(
                "{:016x}",
                (now_ms() as u64) ^ ((std::process::id() as u64) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ),
        }
    };
    format!("{}-{}-{}-{rand_part}", std::process::id(), now_ms(), seq)
}

pub fn with_log_lock<T, F>(
    lock_path: &Path,
    timeout_ms: i64,
    stale_ms: i64,
    f: F,
) -> Result<T, CoreRpcError>
where
    F: FnOnce() -> Result<T, CoreRpcError>,
{
    assert_test_write_allowed_path(lock_path, "mail.withLogLock")?;
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    }
    let started = now_ms();
    let token: String;
    let lock_file = loop {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(lock_path) {
            Ok(mut fh) => {
                token = new_lock_token();
                let init_res = writeln!(fh, "{}\t{}\t{}", std::process::id(), now_ms(), token)
                    .and_then(|()| fh.sync_all());
                if let Err(e) = init_res {
                    drop(fh);
                    let _ = fs::remove_file(lock_path);
                    return Err(CoreRpcError::internal(e.to_string()));
                }
                break fh;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Some(mtime) = file_mtime_ms(lock_path)
                    && now_ms() - mtime > stale_ms
                {
                    let _ = fs::remove_file(lock_path);
                    continue;
                }
                if now_ms() - started >= timeout_ms {
                    return Err(CoreRpcError::new(
                        codes::LOCK_CONFLICT,
                        format!("withLogLock: 获取锁超时 {}", lock_path.display()),
                        5,
                    ));
                }
                let jitter = 2 + (now_ms().unsigned_abs() % 8);
                thread::sleep(Duration::from_millis(jitter));
            }
            Err(e) => return Err(CoreRpcError::internal(e.to_string())),
        }
    };
    let result = f();
    drop(lock_file);
    // Release only our own lock file: if the lock timed out and was
    // taken over (same pid, different token), the file now belongs
    // to the successor and must not be deleted.
    if let Ok(text) = fs::read_to_string(lock_path)
        && text
            .lines()
            .next()
            .and_then(|line| line.split('\t').nth(2))
            .map(str::trim)
            == Some(token.as_str())
    {
        let _ = fs::remove_file(lock_path);
    }
    result
}

fn with_mail_file_lock<T, F>(lock_file: &Path, stale_ms: i64, max_wait_ms: i64, f: F) -> T
where
    F: FnOnce() -> T,
{
    if let Some(parent) = lock_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let deadline = now_ms() + max_wait_ms;
    let mut acquired = false;
    let mut token = String::new();
    while !acquired {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(lock_file) {
            Ok(mut fh) => {
                token = new_lock_token();
                let payload =
                    serde_json::json!({ "pid": std::process::id(), "ts": now_ms(), "token": token });
                let _ = writeln!(fh, "{payload}");
                acquired = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = (|| -> bool {
                    let ino_before = file_ino(lock_file);
                    let mt_before = file_mtime_ms(lock_file);
                    let Ok(text) = fs::read_to_string(lock_file) else {
                        return false;
                    };
                    let Ok(rec) = serde_json::from_str::<Value>(&text) else {
                        return false;
                    };
                    let pid = rec.get("pid").and_then(Value::as_i64).unwrap_or(-1);
                    let ts = rec.get("ts").and_then(Value::as_i64);
                    let is_stale =
                        ts.is_none_or(|t| now_ms() - t > stale_ms) || !is_pid_alive(pid);
                    if is_stale
                        && file_ino(lock_file) == ino_before
                        && file_mtime_ms(lock_file) == mt_before
                    {
                        let tmp = unique_tmp_path(lock_file);
                        if fs::rename(lock_file, &tmp).is_ok() {
                            let _ = fs::remove_file(&tmp);
                        }
                        return true;
                    }
                    false
                })();
                if stale {
                    continue;
                }
                if now_ms() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    let out = f();
    // Release only when the lock file still carries *our* token:
    // after a stale takeover by another thread of this same process
    // (same pid, new token) the file is the successor's and deleting
    // it would break mutual exclusion. Pid alone cannot tell the
    // two apart; legacy token-less files are likewise left alone.
    if acquired
        && let Ok(text) = fs::read_to_string(lock_file)
        && let Ok(rec) = serde_json::from_str::<Value>(&text)
        && rec.get("pid").and_then(Value::as_u64) == Some(u64::from(std::process::id()))
        && rec.get("token").and_then(Value::as_str) == Some(token.as_str())
    {
        let _ = fs::remove_file(lock_file);
    }
    out
}

fn readdir_names_safe(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect()
}

pub fn list_mail_roles(root: &Path) -> Vec<String> {
    let base = root.join("work").join("mail");
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut roles: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| base.join(name).join("queue").exists())
        .collect();
    roles.sort();
    roles
}

fn next_seq_for_ts(office: &MailPaths, ts: i64) -> u64 {
    let prefix = format!("{ts}-");
    let mut seq = 0u64;
    for dir in [&office.queue, &office.delivered, &office.dead] {
        for f in readdir_names_safe(dir) {
            if !f.starts_with(&prefix) || !f.ends_with(".json") || f.starts_with('.') {
                continue;
            }
            let rest = &f[prefix.len()..];
            if let Some(dash) = rest.find('-')
                && let Ok(s) = rest[..dash].parse::<u64>()
                && s >= seq
            {
                seq = s + 1;
            }
        }
    }
    seq
}

fn write_new_letter<F>(
    office: &MailPaths,
    ts: i64,
    from_safe: &str,
    build_record: F,
) -> Result<String, CoreRpcError>
where
    F: Fn(&str) -> Value,
{
    loop {
        let id = format!("{ts}-{}-{from_safe}", pad6(next_seq_for_ts(office, ts)));
        let name = format!("{id}.json");
        let rec = build_record(&id);
        let body = format!(
            "{}\n",
            serde_json::to_string_pretty(&rec)
                .map_err(|e| CoreRpcError::internal(e.to_string()))?
        );
        let dest = office.queue.join(&name);
        let tmp = unique_tmp_path(&dest);
        fs::write(&tmp, body.as_bytes()).map_err(|e| CoreRpcError::internal(e.to_string()))?;
        match fs::hard_link(&tmp, &dest) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp);
                return Ok(id);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&tmp);
                continue;
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(CoreRpcError::internal(e.to_string()));
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct EnqueueMailRequest {
    pub from: String,
    pub to: String,
    pub msg_type: Option<String>,
    pub system: bool,
    pub signed: String,
    pub now: Option<i64>,
    pub ttl_ms: Option<i64>,
    pub target_term: Option<String>,
    pub target_engine: Option<String>,
    pub session_scoped: bool,
    pub bound_native_id: Option<String>,
    pub urgent: bool,
    pub fresh_pre_captured_id: Option<String>,
    pub origin: Option<String>,
    pub summary: Option<String>,
    pub body: Option<String>,
    pub created_at: Option<String>,
    pub idempotency_key: Option<String>,
    pub system_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueMailResult {
    pub id: String,
    pub deduped: bool,
}

fn opt_str_norm(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "—" && *s != "?")
        .map(str::to_string)
}

pub fn enqueue_mail(root: &Path, req: &EnqueueMailRequest) -> Result<EnqueueMailResult, CoreRpcError> {
    assert_writable_root(root, "mail.enqueueMail")?;
    if req.to.trim().is_empty() {
        return Err(CoreRpcError::invalid_params("enqueueMail: 缺少收件人 to"));
    }
    if req.signed.is_empty() {
        return Err(CoreRpcError::invalid_params("enqueueMail: 信件正文 signed 不能为空"));
    }
    let office =
        ensure_mail_office(root, &req.to).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let from_role = if req.from.is_empty() {
        "unknown"
    } else {
        req.from.as_str()
    };
    let is_external = req.origin.as_deref() == Some("external");

    let (
        msg_type,
        system,
        session_scoped,
        bound_native_id,
        urgent,
        fresh_pre_captured_id,
        system_code,
    ) = if is_external {
        (None, false, false, None, false, None, None)
    } else {
        let bn = normalize_native_id(req.bound_native_id.as_deref());
        let fpc = req
            .fresh_pre_captured_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "?" && *s != "—")
            .map(str::to_string);
        let sc = if req.system {
            req.system_code
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        (
            req.msg_type.clone(),
            req.system,
            req.session_scoped,
            bn,
            req.urgent,
            fpc,
            sc,
        )
    };

    let want_origin = if is_external { Some("external") } else { None };
    let want_term = req.target_term.as_deref().filter(|s| !s.is_empty());
    let want_engine = req.target_engine.as_deref().filter(|s| !s.is_empty());
    let want_idem = req
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let sha = sha256_hex(&req.signed);
    let enqueue_lock = office.dir.join(".enqueue.lock");

    with_mail_file_lock(&enqueue_lock, 10_000, 2_000, || {
        if is_external && let Some(ref idem) = want_idem {
            for dir in [&office.queue, &office.delivered] {
                for f in readdir_names_safe(dir) {
                    if !f.ends_with(".json") || f.starts_with('.') {
                        continue;
                    }
                    let Ok(text) = fs::read_to_string(dir.join(&f)) else {
                        continue;
                    };
                    let Ok(rec) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if rec.get("origin").and_then(Value::as_str) == Some("external")
                        && rec.get("from").and_then(Value::as_str) == Some(from_role)
                        && rec.get("idempotency_key").and_then(Value::as_str) == Some(idem.as_str())
                        && let Some(id) = rec.get("id").and_then(Value::as_str)
                    {
                        let _ = append_mail_log(
                            root,
                            &req.to,
                            "dedup",
                            LogFields {
                                from: from_role,
                                to: &req.to,
                                id,
                                reason: "external_idempotency",
                                extra: "origin=external",
                                now: req.now,
                            },
                            None,
                        );
                        return Ok(EnqueueMailResult {
                            id: id.to_string(),
                            deduped: true,
                        });
                    }
                }
            }
        }

        for f in readdir_names_safe(&office.queue) {
            if !f.ends_with(".json") || f.starts_with('.') {
                continue;
            }
            let Ok(text) = fs::read_to_string(office.queue.join(&f)) else {
                continue;
            };
            let Ok(rec) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let same_target = rec.get("targetTerm").and_then(Value::as_str) == want_term
                && rec.get("targetEngine").and_then(Value::as_str) == want_engine;
            let same_origin = rec.get("origin").and_then(Value::as_str) == want_origin;
            let rec_native = opt_str_norm(rec.get("boundNativeId"));
            let cross_session = match (&rec_native, &bound_native_id) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            };
            if rec.get("from").and_then(Value::as_str) == Some(from_role)
                && rec.get("sha256").and_then(Value::as_str) == Some(sha.as_str())
                && same_target
                && same_origin
                && !cross_session
                && let Some(existing_id) = rec.get("id").and_then(Value::as_str)
            {
                let mut patch = Map::new();
                if rec.get("urgent").and_then(Value::as_bool) != Some(true) && urgent {
                    patch.insert("urgent".to_string(), Value::Bool(true));
                }
                if rec.get("sessionScoped").and_then(Value::as_bool) != Some(true) && session_scoped
                {
                    patch.insert("sessionScoped".to_string(), Value::Bool(true));
                }
                if rec_native.is_none()
                    && let Some(ref bn) = bound_native_id
                {
                    patch.insert("boundNativeId".to_string(), Value::String(bn.clone()));
                }
                if opt_str_norm(rec.get("freshPreCapturedId")).is_none()
                    && let Some(ref fpc) = fresh_pre_captured_id
                {
                    patch.insert("freshPreCapturedId".to_string(), Value::String(fpc.clone()));
                }
                if opt_str_norm(rec.get("systemCode")).is_none()
                    && let Some(ref sc) = system_code
                {
                    patch.insert("systemCode".to_string(), Value::String(sc.clone()));
                }
                if !patch.is_empty() {
                    let _ = transition_mail(root, &req.to, existing_id, patch, None);
                }
                let _ = append_mail_log(
                    root,
                    &req.to,
                    "dedup",
                    LogFields {
                        from: from_role,
                        to: &req.to,
                        id: existing_id,
                        reason: "queued_dup",
                        extra: if is_external { "origin=external" } else { "" },
                        now: req.now,
                    },
                    None,
                );
                return Ok(EnqueueMailResult {
                    id: existing_id.to_string(),
                    deduped: true,
                });
            }
        }

        let ts = req.now.filter(|&v| v != 0).unwrap_or_else(now_ms);
        let from_safe = sanitize_role(from_role);
        let ttl = mail_ttl_ms(req.ttl_ms);

        let id = write_new_letter(&office, ts, &from_safe, |mid| {
            let mut m = Map::new();
            m.insert("v".into(), Value::from(1));
            m.insert("id".into(), Value::from(mid));
            m.insert("ts".into(), Value::from(ts));
            m.insert("from".into(), Value::from(from_role));
            m.insert("to".into(), Value::from(req.to.as_str()));
            m.insert(
                "type".into(),
                msg_type.as_deref().map(Value::from).unwrap_or(Value::Null),
            );
            m.insert("system".into(), Value::from(system));
            m.insert("signed".into(), Value::from(req.signed.as_str()));
            m.insert("sha256".into(), Value::from(sha.as_str()));
            m.insert("expiresAt".into(), Value::from(ts + ttl));
            m.insert("state".into(), Value::from("queued"));
            m.insert("attempts".into(), Value::from(0));
            m.insert("holdReason".into(), Value::Null);
            m.insert("via".into(), Value::Null);
            m.insert("deliveredAt".into(), Value::Null);
            m.insert("deadReason".into(), Value::Null);
            m.insert("stashId".into(), Value::Null);
            m.insert(
                "targetTerm".into(),
                want_term.map(Value::from).unwrap_or(Value::Null),
            );
            m.insert(
                "targetEngine".into(),
                want_engine.map(Value::from).unwrap_or(Value::Null),
            );
            m.insert("deliveredTerm".into(), Value::Null);
            m.insert("deliveredEngine".into(), Value::Null);
            if session_scoped {
                m.insert("sessionScoped".into(), Value::Bool(true));
            }
            if let Some(ref bn) = bound_native_id {
                m.insert("boundNativeId".into(), Value::from(bn.as_str()));
            }
            if urgent {
                m.insert("urgent".into(), Value::Bool(true));
            }
            if let Some(ref fpc) = fresh_pre_captured_id {
                m.insert("freshPreCapturedId".into(), Value::from(fpc.as_str()));
            }
            if let Some(ref sc) = system_code {
                m.insert("systemCode".into(), Value::from(sc.as_str()));
            }
            if is_external {
                m.insert("origin".into(), Value::from("external"));
                let created = req
                    .created_at
                    .clone()
                    .unwrap_or_else(|| format_iso_ms(ts));
                m.insert("created_at".into(), Value::from(created));
                m.insert(
                    "summary".into(),
                    Value::from(req.summary.as_deref().unwrap_or("")),
                );
                m.insert(
                    "body".into(),
                    Value::from(req.body.as_deref().unwrap_or("")),
                );
                m.insert(
                    "idempotency_key".into(),
                    want_idem.as_deref().map(Value::from).unwrap_or(Value::Null),
                );
            } else if let Some(ref idem) = want_idem {
                // C1509 #3: persist `idempotency_key` on internal letters too so
                // scheduled tasks can recognize already-sent letters after restart.
                m.insert("idempotency_key".into(), Value::from(idem.as_str()));
            }
            Value::Object(m)
        })?;

        let _ = append_mail_log(
            root,
            &req.to,
            "queued",
            LogFields {
                from: from_role,
                to: &req.to,
                id: &id,
                reason: "",
                extra: if is_external { "origin=external" } else { "" },
                now: Some(ts),
            },
            None,
        );

        if msg_type.as_deref() == Some("watchdog_alert") {
            let _ = supersede_queued_alerts(root, &req.to, "watchdog_alert", &id);
        }

        Ok(EnqueueMailResult { id, deduped: false })
    })
}

pub fn read_mail(root: &Path, role: &str, id: &str) -> Option<Value> {
    if !is_valid_mail_id(id) {
        return None;
    }
    let office = mail_paths(root, role);
    for dir in [&office.queue, &office.delivered, &office.dead] {
        let path = dir.join(format!("{id}.json"));
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
        {
            return Some(val);
        }
    }
    None
}

pub fn list_queue(root: &Path, role: &str) -> Vec<Value> {
    let office = mail_paths(root, role);
    let mut names = readdir_names_safe(&office.queue);
    names.sort();
    let mut out = Vec::new();
    for f in names {
        if !f.ends_with(".json") || f.starts_with('.') {
            continue;
        }
        if let Ok(text) = fs::read_to_string(office.queue.join(&f))
            && let Ok(val) = serde_json::from_str::<Value>(&text)
        {
            out.push(val);
        }
    }
    out
}

fn dir_for_name<'a>(office: &'a MailPaths, name: &str) -> Option<&'a PathBuf> {
    match name {
        "queue" => Some(&office.queue),
        "delivered" => Some(&office.delivered),
        "dead" => Some(&office.dead),
        _ => None,
    }
}

fn terminal_transition_refused(
    dir_name: &str,
    target_dir_name: &str,
    next_state: Option<&str>,
) -> bool {
    if dir_name == "delivered" {
        if target_dir_name != "delivered" {
            return true;
        }
        return next_state.is_some_and(|s| s != "delivered");
    }
    if dir_name == "dead" {
        let reopen = target_dir_name == "queue" && next_state == Some("queued");
        if target_dir_name != "dead" && !reopen {
            return true;
        }
        return target_dir_name == "dead" && next_state.is_some_and(|s| s != "dead");
    }
    false
}

pub fn transition_mail(
    root: &Path,
    role: &str,
    id: &str,
    patch: Map<String, Value>,
    to_dir: Option<&str>,
) -> Result<Option<Value>, CoreRpcError> {
    assert_writable_root(root, "mail.transitionMail")?;
    let office = mail_paths(root, role);
    for dir_name in ["queue", "delivered", "dead"] {
        let src_dir = dir_for_name(&office, dir_name).expect("known dir");
        let file = src_dir.join(format!("{id}.json"));
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let Ok(mut record) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let target_name = to_dir.unwrap_or(dir_name);
        let target_dir = dir_for_name(&office, target_name).unwrap_or(src_dir);
        let next_state = patch.get("state").and_then(Value::as_str);
        if terminal_transition_refused(dir_name, target_name, next_state) {
            return Ok(None);
        }
        let rec_id = record
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_string();
        if let Some(obj) = record.as_object_mut() {
            for (k, v) in patch {
                obj.insert(k, v);
            }
            obj.insert("id".into(), Value::String(rec_id));
            obj.insert("v".into(), Value::from(1));
        }
        let dest = target_dir.join(format!("{id}.json"));
        let body = format!(
            "{}\n",
            serde_json::to_string_pretty(&record)
                .map_err(|e| CoreRpcError::internal(e.to_string()))?
        );
        atomic_write_file(&dest, &body, None).map_err(|e| {
            CoreRpcError::internal(format!(
                "transitionMail: {id} {dir_name} → {target_name} 失败：{e}"
            ))
        })?;
        if target_dir != src_dir
            && let Err(e) = fs::remove_file(&file)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(CoreRpcError::internal(e.to_string()));
        }
        return Ok(Some(record));
    }
    Ok(None)
}

// ---------- Mail Log Volumes ----------

fn log_field(value: &str) -> String {
    let re = Regex::new(r"[\t\r\n]+").expect("valid regex");
    re.replace_all(value, " ").trim().to_string()
}

fn volume_name(start: u64, end: u64) -> String {
    format!("{start:06}-{end:06}.log")
}

#[derive(Debug, Clone)]
struct VolumeInfo {
    name: String,
    start: u64,
    end: u64,
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailLogVolume {
    pub name: String,
    pub start: u64,
    pub end: u64,
    pub count: usize,
    pub first_ts: String,
    pub last_ts: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailLogEntry {
    pub seq: u64,
    pub ts: String,
    pub from: String,
    pub to: String,
    pub id: String,
    pub event: String,
    pub reason: String,
    pub extra: String,
    pub raw: String,
}

#[derive(Debug, Clone, Default)]
pub struct LogFields<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub id: &'a str,
    pub reason: &'a str,
    pub extra: &'a str,
    pub now: Option<i64>,
}

fn read_volume_lines(file: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(file) else {
        return Vec::new();
    };
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn list_volume_infos(dir: &Path) -> Vec<VolumeInfo> {
    let re = Regex::new(r"^(\d+)-(\d+)\.log$").expect("valid regex");
    let mut infos = Vec::new();
    for name in readdir_names_safe(dir) {
        if let Some(c) = re.captures(&name)
            && let (Ok(start), Ok(end)) = (c[1].parse::<u64>(), c[2].parse::<u64>())
        {
            infos.push(VolumeInfo {
                path: dir.join(&name),
                name,
                start,
                end,
            });
        }
    }
    infos.sort_by_key(|v| (v.start, v.end));
    infos
}

pub fn list_mail_log_volumes(root: &Path, role: &str) -> Vec<PathBuf> {
    list_volume_infos(&mail_log_dir(root, role))
        .into_iter()
        .map(|v| v.path)
        .collect()
}

pub fn read_mail_log_lines(root: &Path, role: &str) -> Vec<String> {
    let mut out = Vec::new();
    for info in list_volume_infos(&mail_log_dir(root, role)) {
        out.extend(read_volume_lines(&info.path));
    }
    out
}

fn parse_mail_log_line(raw: &str) -> Option<MailLogEntry> {
    let cols: Vec<&str> = raw.split('\t').collect();
    if cols.len() < 7 {
        return None;
    }
    let seq = cols[0].parse::<u64>().ok()?;
    if seq < 1 {
        return None;
    }
    let extra = if cols.len() > 7 {
        cols[7..].join("\t")
    } else {
        String::new()
    };
    Some(MailLogEntry {
        seq,
        ts: cols[1].to_string(),
        from: cols[2].to_string(),
        to: cols[3].to_string(),
        id: cols[4].to_string(),
        event: cols[5].to_string(),
        reason: cols[6].to_string(),
        extra,
        raw: raw.to_string(),
    })
}

pub fn read_mail_log_entries(root: &Path, role: &str) -> Vec<MailLogEntry> {
    read_mail_log_lines(root, role)
        .iter()
        .filter_map(|l| parse_mail_log_line(l))
        .collect()
}

fn render_mail_log_index(role: &str, volumes: &[MailLogVolume]) -> String {
    let mut lines = vec![
        format!("# 邮局日志索引（{role}）"),
        String::new(),
        "> 一卷一行；序号区间为已写入范围，卷文件名为完整容量区间。".to_string(),
        String::new(),
        "| 卷文件 | 序号区间 | 条数 | 首条时间 | 末条时间 |".to_string(),
        "|---|---|---|---|---|".to_string(),
    ];
    for v in volumes {
        let wrote = if v.count > 0 {
            format!("{}-{}", v.start, v.start + v.count as u64 - 1)
        } else {
            "—".to_string()
        };
        let first = if v.first_ts.is_empty() { "—" } else { &v.first_ts };
        let last = if v.last_ts.is_empty() { "—" } else { &v.last_ts };
        lines.push(format!(
            "| {} | {wrote} | {} | {first} | {last} |",
            v.name, v.count
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}

fn volume_from_disk(info: &VolumeInfo) -> MailLogVolume {
    let lines = read_volume_lines(&info.path);
    let first_ts = lines
        .first()
        .and_then(|l| parse_mail_log_line(l))
        .map(|e| e.ts)
        .unwrap_or_default();
    let last_ts = lines
        .last()
        .and_then(|l| parse_mail_log_line(l))
        .map(|e| e.ts)
        .unwrap_or_default();
    MailLogVolume {
        name: info.name.clone(),
        start: info.start,
        end: info.end,
        count: lines.len(),
        first_ts,
        last_ts,
    }
}

fn write_index_state(dir: &Path, volumes: &[MailLogVolume], role: &str) {
    let state = serde_json::json!({ "v": 1, "volumes": volumes });
    let _ = atomic_write_file(
        &dir.join(MAIL_LOG_INDEX_STATE_NAME),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string())
        ),
        Some(0o644),
    );
    let _ = atomic_write_file(
        &dir.join(MAIL_LOG_INDEX_NAME),
        &render_mail_log_index(role, volumes),
        Some(0o644),
    );
}

fn reconcile_volumes(dir: &Path) -> Vec<MailLogVolume> {
    let infos = list_volume_infos(dir);
    if infos.is_empty() {
        return Vec::new();
    }
    let cached: Option<Vec<MailLogVolume>> = fs::read_to_string(dir.join(MAIL_LOG_INDEX_STATE_NAME))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("volumes").cloned())
        .and_then(|v| serde_json::from_value(v).ok());
    let mut volumes = match cached {
        Some(vs)
            if vs.len() == infos.len()
                && vs
                    .iter()
                    .zip(infos.iter())
                    .all(|(v, i)| v.name == i.name && v.start == i.start && v.end == i.end) =>
        {
            vs
        }
        _ => return infos.iter().map(volume_from_disk).collect(),
    };
    if let (Some(last_v), Some(last_i)) = (volumes.last_mut(), infos.last()) {
        let disk_count = read_volume_lines(&last_i.path).len();
        if last_v.count != disk_count {
            *last_v = volume_from_disk(last_i);
        }
    }
    volumes
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LetterState {
    v: u32,
    seq: u64,
    letters: HashMap<String, LetterStateEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LetterStateEntry {
    event: String,
    reason: String,
    seq: u64,
}

fn apply_letter_event(
    letters: &mut HashMap<String, LetterStateEntry>,
    id: &str,
    event: &str,
    reason: &str,
    seq: u64,
) {
    if !is_valid_mail_id(id) {
        return;
    }
    if TERMINAL_EVENTS.contains(&event) {
        letters.remove(id);
    } else {
        letters.insert(
            id.to_string(),
            LetterStateEntry {
                event: event.to_string(),
                reason: reason.to_string(),
                seq,
            },
        );
    }
}

fn write_letter_state(dir: &Path, state: &mut LetterState) {
    if state.letters.len() > MAIL_LOG_LETTER_STATE_MAX {
        let mut keys: Vec<(String, u64)> = state
            .letters
            .iter()
            .map(|(k, v)| (k.clone(), v.seq))
            .collect();
        keys.sort_by_key(|(_, seq)| *seq);
        let remove_n = state.letters.len() - MAIL_LOG_LETTER_STATE_MAX;
        for (k, _) in keys.into_iter().take(remove_n) {
            state.letters.remove(&k);
        }
    }
    let _ = atomic_write_file(
        &dir.join(MAIL_LOG_LETTER_STATE_NAME),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(state).unwrap_or_else(|_| "{}".to_string())
        ),
        Some(0o644),
    );
}

fn rebuild_letter_state_from_volumes(dir: &Path, infos: &[VolumeInfo]) -> LetterState {
    let mut state = LetterState {
        v: 1,
        seq: 0,
        letters: HashMap::new(),
    };
    for info in infos {
        for raw in read_volume_lines(&info.path) {
            if let Some(entry) = parse_mail_log_line(&raw) {
                apply_letter_event(
                    &mut state.letters,
                    &entry.id,
                    &entry.event,
                    &entry.reason,
                    entry.seq,
                );
                state.seq = state.seq.max(entry.seq);
            }
        }
    }
    write_letter_state(dir, &mut state);
    state
}

fn ensure_letter_state(dir: &Path, actual_seq: u64) -> LetterState {
    if let Ok(text) = fs::read_to_string(dir.join(MAIL_LOG_LETTER_STATE_NAME))
        && let Ok(state) = serde_json::from_str::<LetterState>(&text)
        && state.seq == actual_seq
    {
        return state;
    }
    let infos = list_volume_infos(dir);
    rebuild_letter_state_from_volumes(dir, &infos)
}

pub fn rebuild_mail_log_index(root: &Path, role: &str) -> Result<Vec<MailLogVolume>, CoreRpcError> {
    assert_writable_root(root, "mail.rebuildMailLogIndex")?;
    let dir = mail_log_dir(root, role);
    fs::create_dir_all(&dir).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let infos = list_volume_infos(&dir);
    let volumes: Vec<MailLogVolume> = infos.iter().map(volume_from_disk).collect();
    write_index_state(&dir, &volumes, role);
    let _ = rebuild_letter_state_from_volumes(&dir, &infos);
    Ok(volumes)
}

fn append_mail_log_locked(
    root: &Path,
    role: &str,
    event: &str,
    fields: &LogFields<'_>,
    volume_size: usize,
) -> Result<(u64, PathBuf, String), CoreRpcError> {
    let dir = mail_log_dir(root, role);
    fs::create_dir_all(&dir).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let mut volumes = reconcile_volumes(&dir);
    let actual_seq = volumes
        .last()
        .map(|v| v.start + v.count as u64 - 1)
        .unwrap_or(0);
    let mut letter_state = ensure_letter_state(&dir, actual_seq);
    let seq = actual_seq + 1;
    let ts = format_iso_ms(fields.now.unwrap_or_else(now_ms));
    let reason_safe = log_field(fields.reason);
    let mut cols = vec![
        seq.to_string(),
        ts.clone(),
        log_field(fields.from),
        log_field(fields.to),
        log_field(fields.id),
        log_field(event),
        reason_safe.clone(),
    ];
    if !fields.extra.is_empty() {
        cols.push(log_field(fields.extra));
    }
    let line = cols.join("\t");

    let need_new_vol = volumes
        .last()
        .is_none_or(|v| v.count as u64 >= (v.end - v.start + 1));
    if need_new_vol {
        let start = volumes.last().map(|v| v.end + 1).unwrap_or(1);
        let end = start + volume_size as u64 - 1;
        volumes.push(MailLogVolume {
            name: volume_name(start, end),
            start,
            end,
            count: 0,
            first_ts: String::new(),
            last_ts: String::new(),
        });
    }
    let target = volumes.last_mut().expect("volume exists");
    let file = dir.join(&target.name);
    let mut fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|e| CoreRpcError::internal(e.to_string()))?;
    writeln!(fh, "{line}").map_err(|e| CoreRpcError::internal(e.to_string()))?;
    target.count += 1;
    if target.first_ts.is_empty() {
        target.first_ts = ts.clone();
    }
    target.last_ts = ts;
    write_index_state(&dir, &volumes, role);

    apply_letter_event(
        &mut letter_state.letters,
        fields.id,
        event,
        &reason_safe,
        seq,
    );
    letter_state.seq = seq;
    write_letter_state(&dir, &mut letter_state);
    Ok((seq, file, line))
}

pub fn append_mail_log(
    root: &Path,
    role: &str,
    event: &str,
    fields: LogFields<'_>,
    volume_size: Option<usize>,
) -> Result<(u64, PathBuf, String), CoreRpcError> {
    assert_writable_root(root, "mail.appendMailLog")?;
    let dir = mail_log_dir(root, role);
    fs::create_dir_all(&dir).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let lock_path = dir.join(MAIL_LOG_LOCK_NAME);
    let vol_size = mail_log_volume_size(volume_size);
    with_log_lock(&lock_path, 15_000, 60_000, || {
        append_mail_log_locked(root, role, event, &fields, vol_size)
    })
}

pub fn append_hold_log_once(
    root: &Path,
    role: &str,
    id: &str,
    reason: &str,
    from: &str,
    now: Option<i64>,
) -> Result<(bool, u64), CoreRpcError> {
    assert_writable_root(root, "mail.appendMailLog")?;
    let dir = mail_log_dir(root, role);
    fs::create_dir_all(&dir).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let lock_path = dir.join(MAIL_LOG_LOCK_NAME);
    with_log_lock(&lock_path, 15_000, 60_000, || {
        let volumes = reconcile_volumes(&dir);
        let actual_seq = volumes
            .last()
            .map(|v| v.start + v.count as u64 - 1)
            .unwrap_or(0);
        let state = ensure_letter_state(&dir, actual_seq);
        let reason_safe = log_field(reason);
        if is_valid_mail_id(id)
            && let Some(prev) = state.letters.get(id)
            && prev.event == "hold"
            && prev.reason == reason_safe
        {
            return Ok((false, actual_seq));
        }
        let (seq, _, _) = append_mail_log_locked(
            root,
            role,
            "hold",
            &LogFields {
                from,
                to: role,
                id,
                reason: &reason_safe,
                extra: "",
                now,
            },
            mail_log_volume_size(None),
        )?;
        Ok((true, seq))
    })
}

// ---------- Fallback Log ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrailEntry {
    pub channel: String,
    pub ok: bool,
    pub reason: String,
}

fn sanitize_fallback_field(raw: &str, max: usize) -> String {
    let re = Regex::new(r"[\r\n\t]+").expect("valid regex");
    let s = re.replace_all(raw, " ");
    s.chars()
        .filter(|&c| c >= ' ' && c != '\u{7f}')
        .collect::<String>()
        .trim()
        .chars()
        .take(max)
        .collect()
}

fn compose_channel_trail(trail: &[TrailEntry]) -> String {
    let mut first_failure: HashSet<&str> = HashSet::new();
    let mut parts = Vec::new();
    for t in trail {
        if !t.ok && first_failure.insert(t.channel.as_str()) {
            parts.push(format!("{} 失败({})", t.channel, t.reason));
        }
    }
    if let Some(last) = trail.last()
        && last.ok
    {
        parts.push(format!("{} 成功", last.channel));
    }
    parts.join(" → ")
}

fn cap_fallback_trail(trail: Vec<TrailEntry>) -> Vec<TrailEntry> {
    if trail.len() <= FALLBACK_TRAIL_MAX {
        return trail;
    }
    let split = trail.len() - FALLBACK_TRAIL_RECENT;
    let head_slice = &trail[..split];
    let recent = &trail[split..];
    let mut seen: HashSet<&str> = HashSet::new();
    let mut kept_head = Vec::new();
    for t in head_slice {
        if !t.ok && seen.insert(t.channel.as_str()) {
            kept_head.push(t.clone());
        }
    }
    let budget = FALLBACK_TRAIL_MAX - FALLBACK_TRAIL_RECENT;
    if kept_head.len() > budget {
        kept_head = kept_head[kept_head.len() - budget..].to_vec();
    }
    kept_head.extend_from_slice(recent);
    kept_head
}

pub fn with_channel_attempt(
    record: &Value,
    channel: &str,
    ok: bool,
    reason: &str,
) -> Vec<TrailEntry> {
    let mut prev: Vec<TrailEntry> = record
        .get("fallbackTrail")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    prev.push(TrailEntry {
        channel: channel.to_string(),
        ok,
        reason: reason.to_string(),
    });
    cap_fallback_trail(prev)
}

pub fn append_fallback_log(
    root: &Path,
    from: &str,
    to: &str,
    id: &str,
    trail: &[TrailEntry],
    dead: bool,
) -> Result<bool, CoreRpcError> {
    assert_writable_root(root, "mail.appendFallbackLog")?;
    if !trail.iter().any(|t| !t.ok) {
        return Ok(false);
    }
    if let Some(last) = trail.last()
        && !dead
        && last.ok
        && !trail.iter().any(|t| !t.ok && t.channel != last.channel)
    {
        return Ok(false);
    }
    let parts = compose_channel_trail(trail);
    let summary = if dead {
        format!("{parts} → 投递失败")
    } else {
        parts
    };
    let line = [
        format_iso_ms(now_ms()),
        sanitize_fallback_field(from, 64),
        sanitize_fallback_field(to, 64),
        sanitize_fallback_field(id, 96),
        sanitize_fallback_field(&summary, 512),
    ]
    .join("\t");
    let dir = root.join("work").join("mail");
    fs::create_dir_all(&dir).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let file = dir.join(FALLBACK_LOG_NAME);
    let lock = dir.join(".fallback-log.lock");
    with_log_lock(&lock, 15_000, 60_000, || {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut fh = opts
            .open(&file)
            .map_err(|e| CoreRpcError::internal(e.to_string()))?;
        writeln!(fh, "{line}").map_err(|e| CoreRpcError::internal(e.to_string()))?;
        Ok(true)
    })
}

pub fn settle_mail(
    root: &Path,
    role: &str,
    id: &str,
    patch: Map<String, Value>,
    to_dir: Option<&str>,
) -> Result<Option<Value>, CoreRpcError> {
    let Some(merged) = transition_mail(root, role, id, patch, to_dir)? else {
        return Ok(None);
    };
    let terminal = matches!(to_dir, Some("delivered") | Some("dead"));
    if !terminal || merged.get("fallbackLoggedAt").and_then(Value::as_i64).is_some() {
        return Ok(Some(merged));
    }
    let trail: Vec<TrailEntry> = merged
        .get("fallbackTrail")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if !trail.iter().any(|t| !t.ok) {
        return Ok(Some(merged));
    }
    let from = merged.get("from").and_then(Value::as_str).unwrap_or("");
    let to = merged.get("to").and_then(Value::as_str).unwrap_or(role);
    let written = append_fallback_log(root, from, to, id, &trail, to_dir == Some("dead"))?;
    if written {
        let mut p = Map::new();
        p.insert("fallbackLoggedAt".into(), Value::from(now_ms()));
        return Ok(transition_mail(root, role, id, p, None)?.or(Some(merged)));
    }
    Ok(Some(merged))
}

pub fn apply_hold(
    root: &Path,
    role: &str,
    id: &str,
    reason: &str,
    now: Option<i64>,
    extra_patch: Map<String, Value>,
) -> Result<Option<Value>, CoreRpcError> {
    let Some(rec) = read_mail(root, role, id) else {
        return Ok(None);
    };
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "delivered" || state == "dead" {
        return Ok(None);
    }
    if state == "sending"
        && rec.get("holdReason").and_then(Value::as_str) != Some("send_attempting")
    {
        return Ok(None);
    }
    let prev_reason = rec.get("holdReason").and_then(Value::as_str).unwrap_or("");
    if prev_reason == "manual_clear" && reason != "manual_clear" {
        return Ok(None);
    }
    if prev_reason == "awaiting_rotate" && reason != "awaiting_rotate" && reason != "manual_clear" {
        let member = parse_roster(root).ok().and_then(|r| {
            r.members
                .into_iter()
                .find(|m| m.role == role || m.name == role)
        });
        let member_exists = member.is_some();
        let cur_native = member.and_then(|m| m.native_id);
        if is_seat_hold_active_for_rotate(root, role, cur_native.as_deref(), None, member_exists) {
            return Ok(Some(rec));
        }
    }
    let ts = now.unwrap_or_else(now_ms);
    let first = rec
        .get("holdSince")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .unwrap_or(ts);
    let mut patch = extra_patch;
    patch.insert("state".into(), Value::from("queued"));
    patch.insert("holdReason".into(), Value::from(reason));
    patch.insert("holdSince".into(), Value::from(first));
    patch.insert("escalatedAt".into(), Value::Null);
    patch.insert("attemptInFlight".into(), Value::Null);
    let Some(merged) = transition_mail(root, role, id, patch, None)? else {
        return Ok(None);
    };
    if prev_reason != reason || state != "queued" {
        let from = rec.get("from").and_then(Value::as_str).unwrap_or("");
        let _ = append_mail_log(
            root,
            role,
            "hold",
            LogFields {
                from,
                to: role,
                id,
                reason,
                extra: "",
                now: Some(ts),
            },
            None,
        );
    }
    Ok(Some(merged))
}

pub fn reset_seat_notifications_on_session_change(
    root: &Path,
    role: &str,
    old_native_id: Option<&str>,
    new_native_id: Option<&str>,
    before_ms: Option<i64>,
    cancel_session_scoped: bool,
    reason: &str,
) -> (Vec<String>, Vec<String>) {
    let mut cancelled = Vec::new();
    let mut reset = Vec::new();
    let mut reset_ids = HashSet::new();
    let old_id = normalize_native_id(old_native_id);
    let new_id = normalize_native_id(new_native_id);
    let before_num = before_ms.filter(|&v| v > 0).unwrap_or(0);

    for letter in list_queue(root, role) {
        let Some(id) = letter.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
        let ts = letter.get("ts").and_then(Value::as_i64).unwrap_or(0);
        if cancel_session_scoped
            && letter.get("sessionScoped").and_then(Value::as_bool) == Some(true)
        {
            let bound = opt_str_norm(letter.get("boundNativeId"));
            let obsolete = if let Some(ref nid) = new_id {
                if bound.as_deref() == Some(nid.as_str()) {
                    false
                } else if bound.is_some() {
                    true
                } else {
                    before_num == 0 || ts < before_num
                }
            } else if let (Some(oid), Some(b)) = (&old_id, &bound) {
                b == oid
            } else if before_num > 0 {
                ts < before_num
            } else {
                true
            };
            if obsolete {
                let mut patch = Map::new();
                patch.insert("state".into(), Value::from("dead"));
                patch.insert("deadReason".into(), Value::from(reason));
                patch.insert(
                    "supersededOldNativeId".into(),
                    bound.as_deref().map(Value::from).unwrap_or(Value::Null),
                );
                patch.insert(
                    "supersededNewNativeId".into(),
                    new_id.as_deref().map(Value::from).unwrap_or(Value::Null),
                );
                patch.insert("holdReason".into(), Value::Null);
                patch.insert("holdSince".into(), Value::Null);
                patch.insert("escalatedAt".into(), Value::Null);
                patch.insert("attemptInFlight".into(), Value::Null);
                if let Ok(Some(dead)) = transition_mail(root, role, &id, patch, Some("dead"))
                    && dead.get("state").and_then(Value::as_str) == Some("dead")
                {
                    let r_detail = format!(
                        "{reason}:{}->{}",
                        bound.as_deref().unwrap_or("none"),
                        new_id.as_deref().unwrap_or("none")
                    );
                    let _ = append_mail_log(
                        root,
                        role,
                        "dead",
                        LogFields {
                            from,
                            to: role,
                            id: &id,
                            reason: &r_detail,
                            extra: "",
                            now: None,
                        },
                        None,
                    );
                    cancelled.push(id);
                }
                continue;
            }
        }
        let state = letter.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "queued" {
            continue;
        }
        let ltype = letter.get("type").and_then(Value::as_str).unwrap_or("");
        if ltype == "system" && (before_num == 0 || ts <= before_num) {
            let mut patch = Map::new();
            patch.insert("state".into(), Value::from("dead"));
            patch.insert("deadReason".into(), Value::from(reason));
            patch.insert("holdReason".into(), Value::Null);
            patch.insert("holdSince".into(), Value::Null);
            patch.insert("escalatedAt".into(), Value::Null);
            patch.insert("attemptInFlight".into(), Value::Null);
            if let Ok(Some(dead)) = transition_mail(root, role, &id, patch, Some("dead"))
                && dead.get("state").and_then(Value::as_str) == Some("dead")
            {
                let _ = append_mail_log(
                    root,
                    role,
                    "dead",
                    LogFields {
                        from,
                        to: role,
                        id: &id,
                        reason: &format!("{reason}:stale_system"),
                        extra: "",
                        now: None,
                    },
                    None,
                );
                cancelled.push(id);
            }
            continue;
        }
        let hold_reason = letter.get("holdReason").and_then(Value::as_str).unwrap_or("");
        let delivery_state = letter
            .get("deliveryState")
            .and_then(Value::as_str)
            .unwrap_or("");
        let clearable = ltype != "rotate_first_sentence"
            && (before_num == 0 || ts <= before_num)
            && (CLEARABLE_SESSION_HOLDS.contains(&hold_reason) || delivery_state == "manual_clear");
        if clearable {
            let mut patch = Map::new();
            patch.insert("state".into(), Value::from("queued"));
            patch.insert("holdReason".into(), Value::Null);
            patch.insert("holdSince".into(), Value::Null);
            patch.insert("attemptInFlight".into(), Value::Null);
            patch.insert("lastNotifyAttemptAt".into(), Value::Null);
            if letter.get("deliveryState").is_some() {
                patch.insert("deliveryState".into(), Value::from("queued"));
            }
            if let Ok(Some(_)) = transition_mail(root, role, &id, patch, None)
                && reset_ids.insert(id.clone())
            {
                reset.push(id.clone());
            }
        }
        let notified_at = letter.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0);
        let has_ladder = cancel_session_scoped && ["unreadRemindStage", "unreadEscalatedAt", "notificationCount", "firstNotifiedAt"].iter().any(|k| letter.get(*k).is_some_and(|v| !v.is_null() && v.as_i64() != Some(0) && v.as_str() != Some("")));
        if (notified_at > 0 && (before_num == 0 || notified_at < before_num)) || has_ladder {
            let mut patch = Map::new();
            for k in ["notifiedAt", "lastNotifyAttemptAt", "notificationId", "notifiedVia", "notifiedTerm", "notifiedEngine"] {
                patch.insert(k.into(), Value::Null);
            }
            if cancel_session_scoped {
                for k in ["unreadRemindStage", "unreadEscalatedAt", "notificationCount", "firstNotifiedAt"] { patch.insert(k.into(), Value::Null); }
            }
            if matches!(hold_reason, "notified_unread" | "notified_recent") {
                patch.insert("holdReason".into(), Value::Null);
                patch.insert("holdSince".into(), Value::Null);
            }
            if let Ok(Some(_)) = transition_mail(root, role, &id, patch, None) && reset_ids.insert(id.clone()) {
                reset.push(id);
            }
        }
    }
    if cancel_session_scoped && !reset_ids.is_empty() {
        crate::steps::unread_ladder::clear_seat_unread_stuck_ids(root, role, &reset_ids);
    }
    (cancelled, reset)
}

pub fn supersede_queued_alerts(root: &Path, role: &str, msg_type: &str, keep_id: &str) -> Vec<String> {
    let mut removed = Vec::new();
    let req_id = read_rotate_overlimit_state(root)
        .seats
        .get(role)
        .and_then(|s| s.require_letter_id.as_ref())
        .and_then(|inner| inner.as_deref())
        .map(str::to_string);
    for rec in list_queue(root, role) {
        let Some(id) = rec.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        if id == keep_id || rec.get("type").and_then(Value::as_str) != Some(msg_type) {
            continue;
        }
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(state, "claimed" | "sending" | "escalated") {
            continue;
        }
        let hold = rec.get("holdReason").and_then(Value::as_str).unwrap_or("");
        if matches!(
            hold,
            "manual_clear" | "system_notify_failed" | "system_notify_manual" | "awaiting_rotate"
        ) {
            continue;
        }
        if rec.get("systemCode").and_then(Value::as_str) == Some("rotate_require") {
            continue;
        }
        if req_id.as_deref() == Some(id.as_str()) {
            continue;
        }
        let mut patch = Map::new();
        patch.insert("state".into(), Value::from("dead"));
        patch.insert("deadReason".into(), Value::from("superseded"));
        patch.insert("holdReason".into(), Value::Null);
        patch.insert("holdSince".into(), Value::Null);
        patch.insert("escalatedAt".into(), Value::Null);
        if let Ok(Some(merged)) = transition_mail(root, role, &id, patch, Some("dead"))
            && merged.get("state").and_then(Value::as_str) == Some("dead")
        {
            let from = rec.get("from").and_then(Value::as_str).unwrap_or("");
            let _ = append_mail_log(
                root,
                role,
                "superseded",
                LogFields {
                    from,
                    to: role,
                    id: &id,
                    reason: keep_id,
                    extra: "",
                    now: None,
                },
                None,
            );
            removed.push(id);
        }
    }
    removed
}

fn append_watchdog_alarm(root: &Path, detail: &str) {
    let file = root.join("work").join("status").join("watchdog.md");
    let cell = detail
        .replace(['\r', '\n'], " ")
        .replace('|', "｜")
        .trim()
        .to_string();
    let row = format!("| {} | mail_dead | {cell} |", format_sv_minute(now_ms()));
    let text = fs::read_to_string(&file).unwrap_or_default();
    let header = "|---|---|---|";
    let body = if let Some(idx) = text.find(header) {
        let at = text[idx..]
            .find('\n')
            .map(|n| idx + n + 1)
            .unwrap_or(text.len());
        format!("{}{row}\n{}", &text[..at], &text[at..])
    } else {
        format!(
            "# watchdog 账本（程序独占写——agent 勿手编；human 可读）\n\n## 事件（新在上）\n| 时间 | 事件 | 明细 |\n|---|---|---|\n{row}\n"
        )
    };
    let _ = atomic_write_file(&file, &body, Some(0o644));
}

pub fn expire_and_notify(
    root: &Path,
    now: Option<i64>,
) -> Result<(usize, usize, usize), CoreRpcError> {
    assert_writable_root(root, "mail.expireAndNotify")?;
    let ts = now.unwrap_or_else(now_ms);
    let mut expired = 0usize;
    let mut notified = 0usize;
    let mut alarmed = 0usize;
    let leader = parse_roster(root)
        .ok()
        .and_then(|r| r.members.into_iter().find(|m| m.role == "leader"))
        .map(|m| m.role);

    for role in list_mail_roles(root) {
        for letter in list_queue(root, &role) {
            let exp = letter
                .get("expiresAt")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            if exp > ts {
                continue;
            }
            let state = letter.get("state").and_then(Value::as_str).unwrap_or("");
            if matches!(state, "delivered" | "dead" | "escalated") {
                continue;
            }
            let hold_since = letter.get("holdSince").and_then(Value::as_i64).unwrap_or(0);
            let hold_reason = letter.get("holdReason").and_then(Value::as_str).unwrap_or("");
            if hold_since > 0 || matches!(hold_reason, "manual_clear" | "awaiting_rotate") {
                continue;
            }
            let Some(id) = letter.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let mut patch = Map::new();
            patch.insert("state".into(), Value::from("dead"));
            patch.insert("deadReason".into(), Value::from("expired"));
            let Some(dead) = settle_mail(root, &role, &id, patch, Some("dead"))? else {
                continue;
            };
            if dead.get("state").and_then(Value::as_str) != Some("dead") {
                continue;
            }
            let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
            let to = letter.get("to").and_then(Value::as_str).unwrap_or(&role);
            let _ = append_mail_log(
                root,
                &role,
                "dead",
                LogFields {
                    from,
                    to,
                    id: &id,
                    reason: "expired",
                    extra: "",
                    now: Some(ts),
                },
                None,
            );
            expired += 1;
            if letter.get("type").and_then(Value::as_str) == Some("mail_dead") {
                continue;
            }
            let Some(ref leader_role) = leader else {
                continue;
            };
            if to == leader_role {
                append_watchdog_alarm(
                    root,
                    &format!(
                        "死信 {id}（收件人 {to}，原因 expired）已转死信盒，请运行 codinghub mail list 核查"
                    ),
                );
                alarmed += 1;
                continue;
            }
            let proto = build_protocol_message(&ProtocolMessageOpts {
                root,
                mode: "M",
                from_role: "watchdog",
                to_role: leader_role,
                in_hc_terminal: false,
                msg_type: Some("mail_dead"),
                id: Some(&id),
                code: Some("expired"),
                metric: Some(to),
                ..Default::default()
            });
            if let Ok(res) = proto
                && enqueue_mail(
                    root,
                    &EnqueueMailRequest {
                        from: "watchdog".into(),
                        to: leader_role.clone(),
                        msg_type: Some("mail_dead".into()),
                        system: true,
                        signed: res.signed,
                        now: Some(ts),
                        ..Default::default()
                    },
                )
                .is_ok()
            {
                notified += 1;
            }
        }
    }
    Ok((expired, notified, alarmed))
}

pub fn sweep_delivered(root: &Path, now: Option<i64>) -> Result<usize, CoreRpcError> {
    assert_writable_root(root, "mail.sweepDelivered")?;
    let ts = now.unwrap_or_else(now_ms);
    let mut purged = 0usize;
    for role in list_mail_roles(root) {
        let dir = mail_paths(root, &role).delivered;
        for f in readdir_names_safe(&dir) {
            if !f.ends_with(".json") || f.starts_with('.') {
                continue;
            }
            let file = dir.join(&f);
            let delivered_at = fs::read_to_string(&file)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("deliveredAt").and_then(Value::as_i64))
                .or_else(|| file_mtime_ms(&file))
                .unwrap_or(ts);
            if ts - delivered_at >= DELIVERED_RETENTION_MS && fs::remove_file(&file).is_ok() {
                purged += 1;
            }
        }
    }
    Ok(purged)
}

#[allow(clippy::too_many_arguments)]
pub fn create_stash(
    root: &Path,
    role: &str,
    term: Option<&str>,
    text: &str,
    state: &str,
    mail_id: Option<&str>,
    engine: Option<&str>,
    now: Option<i64>,
    confirmed_draft: Option<bool>,
) -> Result<String, CoreRpcError> {
    assert_writable_root(root, "mail.createStash")?;
    let office =
        ensure_mail_office(root, role).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let ts = now.unwrap_or_else(now_ms);
    let term_safe = sanitize_role(term.unwrap_or("unknown"));
    let tail = sanitize_role(mail_id.unwrap_or("draft"));
    let base = format!("{term_safe}-{ts}-{tail}");
    let mut name = base.clone();
    let mut n = 1u32;
    while office.stash.join(format!("{name}.md")).exists() {
        name = format!("{base}-{n}");
        n += 1;
    }
    let mut meta = Map::new();
    meta.insert("v".into(), Value::from(1));
    meta.insert("stashId".into(), Value::from(name.as_str()));
    meta.insert("role".into(), Value::from(role));
    meta.insert("term".into(), term.map(Value::from).unwrap_or(Value::Null));
    meta.insert(
        "engine".into(),
        engine
            .filter(|s| !s.is_empty())
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    meta.insert("createdAt".into(), Value::from(ts));
    meta.insert("state".into(), Value::from(state));
    meta.insert(
        "mailId".into(),
        mail_id.map(Value::from).unwrap_or(Value::Null),
    );
    meta.insert("chars".into(), Value::from(text.chars().count() as i64));
    meta.insert("sha256".into(), Value::from(sha256_hex(text)));
    if let Some(cd) = confirmed_draft {
        meta.insert("confirmedDraft".into(), Value::Bool(cd));
    }
    atomic_write_file(&office.stash.join(format!("{name}.md")), text, Some(0o600))
        .map_err(|e| CoreRpcError::internal(e.to_string()))?;
    let meta_body = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(meta))
            .map_err(|e| CoreRpcError::internal(e.to_string()))?
    );
    atomic_write_file(
        &office.stash.join(format!("{name}.json")),
        &meta_body,
        Some(0o600),
    )
    .map_err(|e| CoreRpcError::internal(e.to_string()))?;
    Ok(name)
}

pub fn delete_stashes_for_mail(
    root: &Path,
    role: &str,
    mail_id: &str,
) -> Result<usize, CoreRpcError> {
    assert_writable_root(root, "mail.deleteStashesForMail")?;
    let dir = mail_paths(root, role).stash;
    let mut removed = 0usize;
    for f in readdir_names_safe(&dir) {
        if !f.ends_with(".json") || f.starts_with('.') {
            continue;
        }
        let Ok(text) = fs::read_to_string(dir.join(&f)) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if meta.get("mailId").and_then(Value::as_str) != Some(mail_id) {
            continue;
        }
        let base = f.strip_suffix(".json").unwrap_or(&f);
        if fs::remove_file(dir.join(&f)).is_ok() {
            let _ = fs::remove_file(dir.join(format!("{base}.md")));
            removed += 1;
        }
    }
    Ok(removed)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrateLegacyResult {
    pub letters: usize,
    pub stashes: usize,
    pub skipped: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

pub fn migrate_legacy_handoffs(
    root: &Path,
    role: &str,
) -> Result<MigrateLegacyResult, CoreRpcError> {
    assert_writable_root(root, "mail.migrateLegacyHandoffs")?;
    let mut out = MigrateLegacyResult::default();
    let inbox_dir = root.join("work").join("handoffs").join(role).join(".inbox");
    if inbox_dir.exists() {
        for f in readdir_names_safe(&inbox_dir) {
            if !f.ends_with(".json") || f.starts_with('.') {
                continue;
            }
            let file = inbox_dir.join(&f);
            let Ok(text) = fs::read_to_string(&file) else {
                out.skipped += 1;
                continue;
            };
            let Ok(legacy) = serde_json::from_str::<Value>(&text) else {
                out.skipped += 1;
                continue;
            };
            let Some(signed) = legacy
                .get("signed")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                out.skipped += 1;
                continue;
            };
            let from = legacy
                .get("from")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(role);
            let to = legacy
                .get("to")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(role);
            let ts = legacy.get("ts").and_then(Value::as_i64).unwrap_or_else(now_ms);
            let raw_type = legacy
                .get("rawType")
                .and_then(Value::as_str)
                .map(str::to_string);
            match enqueue_mail(
                root,
                &EnqueueMailRequest {
                    from: from.to_string(),
                    to: to.to_string(),
                    msg_type: raw_type,
                    system: false,
                    signed: signed.to_string(),
                    now: Some(ts),
                    ..Default::default()
                },
            ) {
                Ok(res) => {
                    let _ = fs::remove_file(&file);
                    out.letters += 1;
                    let _ = append_mail_log(
                        root,
                        to,
                        "migrated",
                        LogFields {
                            from,
                            to,
                            id: &res.id,
                            reason: "inbox",
                            extra: "",
                            now: Some(ts),
                        },
                        None,
                    );
                }
                Err(e) => {
                    out.failed += 1;
                    out.errors.push(format!("{f}: {}", e.message));
                }
            }
        }
        let _ = fs::remove_dir(&inbox_dir);
    }
    let stash_file = root
        .join("work")
        .join("handoffs")
        .join(role)
        .join(".stashed-draft.txt");
    if stash_file.exists()
        && let Ok(text) = fs::read_to_string(&stash_file)
    {
        let mut migrated_ok = true;
        if !text.trim().is_empty() {
            let term = parse_roster(root)
                .ok()
                .and_then(|r| r.members.into_iter().find(|m| m.role == role))
                .and_then(|m| m.hc_term)
                .filter(|t| !t.is_empty() && t != "—")
                .unwrap_or_else(|| role.to_string());
            match create_stash(
                root,
                role,
                Some(&term),
                &text,
                "pending_restore",
                None,
                None,
                None,
                None,
            ) {
                Ok(stash_id) => {
                    out.stashes += 1;
                    let _ = append_mail_log(
                        root,
                        role,
                        "migrated",
                        LogFields {
                            from: role,
                            to: role,
                            id: &stash_id,
                            reason: "stashed-draft",
                            extra: "",
                            now: None,
                        },
                        None,
                    );
                }
                Err(e) => {
                    migrated_ok = false;
                    out.failed += 1;
                    out.errors.push(format!(".stashed-draft.txt: {}", e.message));
                }
            }
        }
        if migrated_ok {
            let _ = fs::remove_file(&stash_file);
        }
    }
    Ok(out)
}

pub fn kick_mail(root: &Path, role: &str) -> Result<(), CoreRpcError> {
    assert_writable_root(root, "mail.kickMail")?;
    let office =
        ensure_mail_office(root, role).map_err(|e| CoreRpcError::internal(e.to_string()))?;
    atomic_write_file(&office.dir.join(".kick"), &format!("{}\n", now_ms()), None)
        .map_err(|e| CoreRpcError::internal(e.to_string()))
}

pub fn retry_dead_mail(
    root: &Path,
    role: &str,
    id: &str,
    caller: Option<&VerifiedCaller>,
    ttl_override: Option<i64>,
) -> Result<Value, CoreRpcError> {
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    if !vc.is_verified_host_human() {
        return Err(CoreRpcError::new(
            codes::ROLE_FORBIDDEN,
            "权限越界：retry 仅限宿主机 human（hc 终端内代理不得重投死信）",
            2,
        ));
    }
    let Some(record) = read_mail(root, role, id) else {
        return Err(CoreRpcError::invalid_params(format!(
            "未找到信件 {id}（{role}）"
        )));
    };
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "dead" {
        return Err(CoreRpcError::invalid_params(format!(
            "信件 {id} 状态为 {state}，仅死信（dead）可重投"
        )));
    }
    let mut patch = Map::new();
    patch.insert("state".into(), Value::from("queued"));
    patch.insert("attempts".into(), Value::from(0));
    patch.insert("holdReason".into(), Value::Null);
    patch.insert("holdSince".into(), Value::Null);
    patch.insert("escalatedAt".into(), Value::Null);
    patch.insert("deliveredAt".into(), Value::Null);
    patch.insert("deadReason".into(), Value::Null);
    patch.insert("via".into(), Value::Null);
    patch.insert(
        "expiresAt".into(),
        Value::from(now_ms() + mail_ttl_ms(ttl_override)),
    );
    let merged = transition_mail(root, role, id, patch, Some("queue"))?
        .ok_or_else(|| CoreRpcError::internal("transition_refused"))?;
    let from = record.get("from").and_then(Value::as_str).unwrap_or("");
    let _ = append_mail_log(
        root,
        role,
        "queued",
        LogFields {
            from,
            to: role,
            id,
            reason: "retry",
            extra: "",
            now: None,
        },
        None,
    );
    let _ = kick_mail(root, role);
    Ok(merged)
}

/// Resolves the caller's mailbox role from a core-verified [`VerifiedCaller`].
pub fn resolve_read_role(caller: Option<&VerifiedCaller>) -> Result<String, CoreRpcError> {
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    if vc.is_external {
        return Err(CoreRpcError::new(
            codes::ROLE_FORBIDDEN,
            "外部调用方无权读取本地席位信箱",
            2,
        ));
    }
    let seat = vc
        .seat
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            if vc.hc_term.is_some() {
                CoreRpcError::new(
                    codes::ROLE_UNMAPPED,
                    "无法将调用方 herdr 终端映射到项目 roster 席位，禁止读取信箱",
                    3,
                )
            } else {
                CoreRpcError::new(
                    codes::ROLE_UNMAPPED,
                    "无法确认调用者职位——read 只允许在册 hc 终端内的本人执行",
                    2,
                )
            }
        })?;
    Ok(seat.to_string())
}

/// Synchronous unbuffered line write to a raw fd (default stdout = 1),
/// retrying `EINTR` and bounding `EAGAIN`/`EWOULDBLOCK` to 1s (mirroring JS `writeStdoutLineSync`).
pub fn write_stdout_line_sync(line: &str, fd: i32) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');

    #[cfg(unix)]
    {
        let mut offset = 0usize;
        let mut eagain_deadline: Option<i64> = None;
        while offset < bytes.len() {
            let n = unsafe {
                libc::write(
                    fd,
                    bytes[offset..].as_ptr().cast::<libc::c_void>(),
                    bytes.len() - offset,
                )
            };
            if n > 0 {
                offset += n as usize;
                eagain_deadline = None;
                continue;
            }
            if n == 0 {
                let now = now_ms();
                let dl = *eagain_deadline.get_or_insert(now + 1_000);
                let left = dl - now;
                if left <= 0 {
                    return Err(std::io::Error::other(
                        "writeStdoutLineSync: write returned 0 bytes",
                    ));
                }
                thread::sleep(Duration::from_millis(left.min(20) as u64));
                continue;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    let now = now_ms();
                    let dl = *eagain_deadline.get_or_insert(now + 1_000);
                    let left = dl - now;
                    if left <= 0 {
                        return Err(err);
                    }
                    thread::sleep(Duration::from_millis(left.min(20) as u64));
                }
                _ => return Err(err),
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = fd;
        let mut out = std::io::stdout().lock();
        out.write_all(&bytes)?;
        out.flush()
    }
}

pub fn release_rotate_overlimit_hold(
    root: &Path,
    role: &str,
    clear_state: bool,
) -> Result<(bool, usize), CoreRpcError> {
    assert_writable_root(root, "mail.releaseRotateOverlimitHold")?;
    let cleared = if clear_state {
        clear_rotate_overlimit_seat(root, role)
    } else {
        false
    };
    let mut released = 0usize;
    for letter in list_queue(root, role) {
        if letter.get("holdReason").and_then(Value::as_str) != Some("awaiting_rotate") {
            continue;
        }
        if let Some(id) = letter.get("id").and_then(Value::as_str) {
            let mut patch = Map::new();
            patch.insert("holdReason".into(), Value::Null);
            patch.insert("holdSince".into(), Value::Null);
            patch.insert("lastNotifyAttemptAt".into(), Value::Null);
            if transition_mail(root, role, id, patch, None).is_ok() {
                released += 1;
            }
        }
    }
    if released > 0 {
        let _ = kick_mail(root, role);
    }
    Ok((cleared, released))
}

pub fn supervisor_delegation_tail(
    root: &Path,
    role: &str,
    letter: &Value,
    roster_opt: Option<&ParsedRoster>,
) -> Option<String> {
    if letter.get("system").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if letter.get("type").and_then(Value::as_str).map(str::trim) == Some("stage_pass") {
        return None;
    }
    let owned;
    let roster = match roster_opt {
        Some(r) => r,
        None => {
            owned = parse_roster(root).ok()?;
            &owned
        }
    };
    let member = roster
        .members
        .iter()
        .find(|m| m.role == role || m.name == role)?;
    let position = if member.position.is_empty() {
        member.role.as_str()
    } else {
        member.position.as_str()
    };
    if position != "supervisor" {
        return None;
    }
    let paused_re = Regex::new(r"(?i)⏸|\b(?:pause|paused|hold|disabled|off)\b|停用|禁用")
        .expect("valid regex");
    let has_enabled_subcli = roster.subclis.iter().any(|s| {
        let owner_match = s.parent_name == member.name;
        let cli_ok = !s.cli.is_empty() && s.cli != "—" && s.cli != "-";
        let active = !paused_re.is_match(&s.status);
        owner_match && cli_ok && active
    });
    if has_enabled_subcli {
        render_system_prompt("mail_supervisor_subcli_tail", &[]).ok()
    } else {
        render_system_prompt("mail_supervisor_subagent_tail", &[]).ok()
    }
}

/// Stage 198 S1: 1-line `mail read` soft-control hint ONLY on `agy` Tier 6.
pub fn agy_subagent_soft_control_tail(
    root: &Path,
    role: &str,
    roster_opt: Option<&ParsedRoster>,
) -> Option<String> {
    let launch_orch = std::env::var("CODINGHUB_AGY_LAUNCH_ORCHESTRATOR").ok();
    let panel_dir = std::env::var("CODINGHUB_AGENT_PANEL_DATA_DIR").ok();
    let app_dir = std::env::var("CODINGHUB_AGY_APP_DATA_DIR").ok();
    let home = std::env::var("HOME").ok();
    agy_subagent_soft_control_tail_with_env(
        root, role, roster_opt, launch_orch.as_deref(), panel_dir.as_deref(), app_dir.as_deref(), home.as_deref(),
    )
}

pub fn agy_subagent_soft_control_tail_with_env(
    root: &Path,
    role: &str,
    roster_opt: Option<&ParsedRoster>,
    launch_orch_env: Option<&str>,
    panel_dir_env: Option<&str>,
    app_dir_env: Option<&str>,
    home_env: Option<&str>,
) -> Option<String> {
    let owned;
    let roster = match roster_opt {
        Some(r) => r,
        None => { owned = parse_roster(root).ok()?; &owned }
    };
    let member = roster.members.iter().find(|m| m.name == role || m.role == role)?;
    let engine = member.engine.as_deref().unwrap_or("").trim().to_ascii_lowercase();
    if engine != "agy" && engine != "antigravity" { return None; }
    let paused_re = Regex::new(r"(?i)⏸|\b(?:pause|paused|hold|disabled|off)\b|停用|禁用").expect("valid regex");
    if roster.subclis.iter().any(|s| {
        s.parent_name == member.name && !s.cli.is_empty() && s.cli != "—" && s.cli != "-" && !paused_re.is_match(&s.status)
    }) {
        return None;
    }
    let app_path = app_dir_env.map(str::trim).filter(|s| !s.is_empty()).map(Path::new);
    let home_path = home_env.map(str::trim).filter(|s| !s.is_empty()).map(Path::new);
    if codinghub_engines::mail_inject::is_agy_orchestrator_active(
        app_path, member.native_id.as_deref(), launch_orch_env, home_path,
    ) {
        return None;
    }
    let panel_dir = panel_dir_env.map(str::trim).filter(|s| !s.is_empty())?;
    let val: Value = serde_json::from_str(&std::fs::read_to_string(Path::new(panel_dir).join("agent-default-runtime-settings.json")).ok()?).ok()?;
    let base = val.get("antigravity")?.get("subagentModel")?.as_str()?.trim();
    if base.is_empty() { return None; }
    let formatted = if base.ends_with(" (High)") { base.to_string() } else { format!("{base} (High)") };
    Some(format!("[子代理模型] 当前面板子代理模型：{formatted}（未启用 subcli 且非 Orchestrator；调用 invoke_subagent 时请指定该模型）"))
}

const LEADER_ANCHOR_EVERY_N_READS: u64 = 5;
const LEADER_ANCHOR_INTERVAL_MS: i64 = 30 * 60_000;

/// T856 (S1): For non-solo project `leader`, emit `mail_leader_rule_anchor`
/// every 5 `mail read` deliveries or when >= 30 minutes have elapsed since the
/// last anchor. Solo `leader` (0 active supervisors), `supervisor`, and
/// unreadable rosters receive `None`.
pub fn leader_rule_anchor_tail(
    root: &Path,
    role: &str,
    roster_opt: Option<&ParsedRoster>,
    now_ms: i64,
) -> Option<String> {
    let owned;
    let roster = match roster_opt {
        Some(r) => r,
        None => {
            owned = parse_roster(root).ok()?;
            &owned
        }
    };
    let member = roster
        .members
        .iter()
        .find(|m| m.role == role || m.name == role)?;
    let position = if member.position.is_empty() {
        member.role.as_str()
    } else {
        member.position.as_str()
    };
    if position != "leader" {
        return None;
    }
    let has_active_supervisor = roster.members.iter().any(|m| {
        let p = if m.position.is_empty() {
            m.role.as_str()
        } else {
            m.position.as_str()
        };
        let s = m.status.as_deref().unwrap_or("").trim().to_ascii_lowercase();
        let inactive = s.contains("停用")
            || s.contains("禁用")
            || s.contains("离岗")
            || s.contains("retired")
            || s.contains("disabled")
            || s.contains("paused")
            || s.contains("off")
            || s.contains('⏸');
        p == "supervisor" && !inactive
    });
    if !has_active_supervisor {
        return None;
    }

    let state_path = mail_paths(root, role).dir.join(".leader-anchor-state.json");
    let prev = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let prev_count = prev
        .as_ref()
        .and_then(|v| v.get("readCount").and_then(Value::as_u64))
        .unwrap_or(0);
    let prev_ts = prev
        .as_ref()
        .and_then(|v| v.get("lastAnchorAtMs").and_then(Value::as_i64))
        .unwrap_or(0);

    let next_count = prev_count.saturating_add(1);
    let due_by_count = next_count >= LEADER_ANCHOR_EVERY_N_READS;
    let due_by_time = prev_ts > 0 && now_ms.saturating_sub(prev_ts) >= LEADER_ANCHOR_INTERVAL_MS;
    let emit = due_by_count || due_by_time;
    let (save_count, save_ts) = if emit {
        (0u64, now_ms)
    } else {
        (next_count, if prev_ts > 0 { prev_ts } else { now_ms })
    };
    let payload = serde_json::json!({
        "readCount": save_count,
        "lastAnchorAtMs": save_ts,
    });
    if let Some(parent) = state_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&state_path, payload.to_string());

    if emit {
        render_system_prompt("mail_leader_rule_anchor", &[]).ok()
    } else {
        None
    }
}

/// Builds the watch-channel rearm instruction matching `scripts/mail.mjs:1499-1528` by
/// delegating directly to `crate::channels::watch::{WatchParams, resolve_watch_dir, build_rearm_instruction}`.
/// Reads channel configuration from `engines.json` via `crate::config` (never hardcodes engines).
pub fn build_watch_rearm_instruction(
    root: &Path,
    role: &str,
    roster_opt: Option<&ParsedRoster>,
    engines_override: Option<&Path>,
) -> Option<String> {
    let owned;
    let roster = match roster_opt {
        Some(r) => r,
        None => {
            owned = parse_roster(root).ok()?;
            &owned
        }
    };
    let member = roster
        .members
        .iter()
        .find(|m| m.role == role || m.name == role)?;
    let engine_raw = member.engine.as_deref().unwrap_or("").trim();
    if engine_raw.is_empty() {
        return None;
    }
    let cfg = crate::config::load_engine_mail_config(engine_raw, engines_override).ok()?;
    if !cfg.channels.iter().any(|c| c == "watch") || !cfg.is_channel_enabled("watch") {
        return None;
    }
    let empty_map = Map::new();
    let watch_params = cfg.channel_params("watch").unwrap_or(&empty_map);
    let parsed = crate::channels::watch::WatchParams::from_params(watch_params).ok()?;
    let safe_key = crate::channels::watch::safe_seat_key(role);
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    let project_root = if !root.as_os_str().is_empty() {
        Some(root)
    } else {
        None
    };
    let watch_dir = crate::channels::watch::resolve_watch_dir(
        &parsed.watch_dir,
        project_root,
        &safe_key,
        xdg.as_deref(),
    );
    crate::channels::watch::build_rearm_instruction(engine_raw, &watch_dir, watch_params).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadMailboxOutcome {
    pub ok: bool,
    pub role: String,
    pub count: usize,
    pub delivered: Vec<String>,
    pub remaining: usize,
    pub held_for_rotate: usize,
    pub concurrent: Vec<String>,
    pub kicked: bool,
    pub lines: Vec<String>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rearm_instruction: Option<String>,
}

/// Reads the caller's own mailbox, streaming each line through `out` before marking
/// each letter as delivered. Verifies caller ownership (rejecting external callers and
/// cross-seat reads; only verified host `human` or the seat owner may read).
pub fn read_own_mailbox_with_output<F>(
    root: &Path,
    role: &str,
    caller: Option<&VerifiedCaller>,
    now: Option<i64>,
    rotate_v2_env: Option<&str>,
    current_native_id: Option<&str>,
    mut out: F,
) -> Result<ReadMailboxOutcome, CoreRpcError>
where
    F: FnMut(&str) -> std::io::Result<()>,
{
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    if vc.is_external {
        return Err(CoreRpcError::new(
            codes::ROLE_FORBIDDEN,
            "外部调用方无权读取本地席位信箱",
            2,
        ));
    }
    if !vc.is_verified_host_human() {
        let seat = vc
            .seat
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CoreRpcError::new(
                    codes::ROLE_UNMAPPED,
                    "无法确认调用者职位——read 只允许在册 hc 终端内的本人执行",
                    2,
                )
            })?;
        if seat != role {
            return Err(CoreRpcError::new(
                codes::ROLE_FORBIDDEN,
                format!("禁止跨席位读信：调用方 \"{seat}\" 无权读取 \"{role}\" 信箱"),
                2,
            ));
        }
    }
    assert_writable_root(root, "mail.readOwnMailbox")?;

    let env_v2 = std::env::var("CODINGHUB_ROTATE_OVERLIMIT_V2").ok();
    let effective_v2_env = rotate_v2_env.or(env_v2.as_deref());
    let ts = now.unwrap_or_else(now_ms);
    let office = mail_paths(root, role);
    let read_lock = office.dir.join(".read.lock");

    let outcome = with_mail_file_lock(&read_lock, 10_000, 2_000, || {
        let all_letters = list_queue(root, role);
        let roster = parse_roster(root).ok();
        let member = roster
            .as_ref()
            .and_then(|r| r.members.iter().find(|m| m.role == role || m.name == role));
        let roster_member_exists = member.is_some();
        let resolved_native = current_native_id
            .map(str::to_string)
            .or_else(|| member.and_then(|m| m.native_id.clone()));
        let v2_enabled = is_rotate_overlimit_v2_enabled(effective_v2_env);
        let mut hold_active = is_seat_hold_active_for_rotate(
            root,
            role,
            resolved_native.as_deref(),
            effective_v2_env,
            roster_member_exists,
        );
        let letters: Vec<Value> = if hold_active {
            all_letters
                .iter()
                .filter(|l| {
                    is_rotate_passable_letter(
                        l.get("from").and_then(Value::as_str).unwrap_or(""),
                        l.get("system").and_then(Value::as_bool).unwrap_or(false),
                        l.get("systemCode").and_then(Value::as_str),
                    )
                })
                .cloned()
                .collect()
        } else {
            all_letters.clone()
        };
        let held_for_rotate = all_letters.len().saturating_sub(letters.len());
        let mut lines = Vec::new();
        if letters.is_empty() {
            let empty_line = if held_for_rotate > 0 {
                format!(
                    "（邮局：{role} 没有可投未读信；另有 {held_for_rotate} 封普通信因等待重生暂留邮局）"
                )
            } else {
                format!("（邮局：{role} 没有未读信）")
            };
            if let Err(e) = out(&empty_line) {
                return ReadMailboxOutcome {
                    ok: false,
                    role: role.to_string(),
                    count: 0,
                    delivered: Vec::new(),
                    remaining: held_for_rotate,
                    held_for_rotate,
                    concurrent: Vec::new(),
                    kicked: false,
                    lines,
                    error: Some("output_failed".to_string()),
                    failed_id: None,
                    detail: Some(e.to_string()),
                    rearm_instruction: None,
                };
            }
            lines.push(empty_line);
            return ReadMailboxOutcome {
                ok: true,
                role: role.to_string(),
                count: 0,
                delivered: Vec::new(),
                remaining: held_for_rotate,
                held_for_rotate,
                concurrent: Vec::new(),
                kicked: false,
                lines,
                error: None,
                failed_id: None,
                detail: None,
                rearm_instruction: None,
            };
        }

        let title = format!("# 邮局未读信（{role}，{} 封）", letters.len());
        let mut delivered = Vec::new();
        let mut err: Option<String> = None;
        let mut failed_id: Option<String> = None;
        let mut detail: Option<String> = None;

        if let Err(e) = out(&title) {
            err = Some("output_failed".to_string());
            detail = Some(e.to_string());
        } else {
            lines.push(title);
        }

        if err.is_none() {
            for letter in &letters {
                let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
                let sys = letter.get("system").and_then(Value::as_bool).unwrap_or(false);
                let sc = letter.get("systemCode").and_then(Value::as_str);
                if hold_active && !is_rotate_passable_letter(from, sys, sc) {
                    continue;
                }
                let Some(id) = letter.get("id").and_then(Value::as_str).map(str::to_string) else {
                    continue;
                };
                let header = if letter.get("origin").and_then(Value::as_str) == Some("external") {
                    format!("===== {id} | from {from} [external] =====")
                } else {
                    format!("===== {id} | from {from} =====")
                };
                let signed = letter
                    .get("signed")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tail = supervisor_delegation_tail(root, role, letter, roster.as_ref());

                let emit_res = (|| -> std::io::Result<()> {
                    out("")?;
                    out(&header)?;
                    out(&signed)?;
                    if let Some(ref t) = tail {
                        out(t)?;
                    }
                    Ok(())
                })();
                if let Err(e) = emit_res {
                    failed_id = Some(id);
                    err = Some("output_failed".to_string());
                    detail = Some(e.to_string());
                    break;
                }
                lines.push(String::new());
                lines.push(header);
                lines.push(signed);
                if let Some(t) = tail {
                    lines.push(t);
                }

                let mut patch = Map::new();
                patch.insert("state".into(), Value::from("delivered"));
                patch.insert("readAt".into(), Value::from(ts));
                patch.insert("deliveredAt".into(), Value::from(ts));
                patch.insert("holdReason".into(), Value::Null);
                patch.insert("holdSince".into(), Value::Null);
                patch.insert("escalatedAt".into(), Value::Null);
                match transition_mail(root, role, &id, patch, Some("delivered")) {
                    Ok(Some(moved))
                        if moved.get("state").and_then(Value::as_str) == Some("delivered") => {}
                    Ok(_) => {
                        failed_id = Some(id);
                        err = Some("transition_refused".to_string());
                        break;
                    }
                    Err(e) => {
                        failed_id = Some(id);
                        err = Some("transition_failed".to_string());
                        detail = Some(e.message);
                        break;
                    }
                }
                delivered.push(id.clone());
                if v2_enabled
                    && sys
                    && (sc == Some("rotate_require")
                        || (from == "watchdog"
                            && letter.get("type").and_then(Value::as_str)
                                == Some("rotate_require")))
                    && mark_rotate_require_delivered(root, role, &id, ts)
                {
                    hold_active = true;
                }
                if let Err(e) = append_mail_log(
                    root,
                    role,
                    "read",
                    LogFields {
                        from,
                        to: role,
                        id: &id,
                        reason: "",
                        extra: "",
                        now: Some(ts),
                    },
                    None,
                ) {
                    failed_id = Some(id);
                    err = Some("log_failed".to_string());
                    detail = Some(e.message);
                    break;
                }
            }
        }
        if err.is_none() {
            let footer = format!("（已读 {} 封）", delivered.len());
            if let Err(e) = out("").and_then(|()| out(&footer)) {
                err = Some("output_failed".to_string());
                detail = Some(e.to_string());
            } else {
                lines.push(String::new());
                lines.push(footer);
                if !delivered.is_empty()
                    && let Some(anchor) = leader_rule_anchor_tail(root, role, roster.as_ref(), ts)
                {
                    let _ = out("");
                    let _ = out(&anchor);
                    lines.push(String::new());
                    lines.push(anchor);
                }
                if !delivered.is_empty()
                    && let Some(agy_hint) = agy_subagent_soft_control_tail(root, role, roster.as_ref())
                {
                    let _ = out("");
                    let _ = out(&agy_hint);
                    lines.push(String::new());
                    lines.push(agy_hint);
                }
            }
        }
        let original_ids: HashSet<String> = all_letters
            .iter()
            .filter_map(|l| l.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let queue_after = list_queue(root, role);
        let concurrent: Vec<String> = queue_after
            .iter()
            .filter(|l| {
                let id_ok = l
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !original_ids.contains(id));
                let passable = !hold_active
                    || is_rotate_passable_letter(
                        l.get("from").and_then(Value::as_str).unwrap_or(""),
                        l.get("system").and_then(Value::as_bool).unwrap_or(false),
                        l.get("systemCode").and_then(Value::as_str),
                    );
                id_ok && passable
            })
            .filter_map(|l| l.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let kicked = if !concurrent.is_empty() {
            kick_mail(root, role).is_ok()
        } else {
            false
        };
        let rearm_instruction = if err.is_none() && !delivered.is_empty() {
            let instr = build_watch_rearm_instruction(root, role, roster.as_ref(), None);
            if let Some(ref text) = instr {
                let _ = out("");
                let _ = out(text);
                lines.push(String::new());
                lines.push(text.clone());
            }
            instr
        } else {
            None
        };
        ReadMailboxOutcome {
            ok: err.is_none(),
            role: role.to_string(),
            count: letters.len(),
            delivered,
            remaining: queue_after.len(),
            held_for_rotate,
            concurrent,
            kicked,
            lines,
            error: err,
            failed_id,
            detail,
            rearm_instruction,
        }
    });
    Ok(outcome)
}

pub fn read_own_mailbox(
    root: &Path,
    role: &str,
    caller: Option<&VerifiedCaller>,
    now: Option<i64>,
    rotate_v2_env: Option<&str>,
    current_native_id: Option<&str>,
) -> Result<ReadMailboxOutcome, CoreRpcError> {
    read_own_mailbox_with_output(
        root,
        role,
        caller,
        now,
        rotate_v2_env,
        current_native_id,
        |_| Ok(()),
    )
}

#[cfg(test)]
mod lock_token_tests {
    use super::*;
    use std::sync::mpsc;

    /// Holder A is stale-taken-over by holder B (same process, same
    /// pid); when A finally exits it must not delete B's lock file,
    /// because the on-disk token no longer matches A's. B's own exit
    /// still removes it.
    #[test]
    fn mail_file_lock_release_keeps_successor_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join(".enqueue.lock");
        let (a_holding_tx, a_holding_rx) = mpsc::channel::<()>();
        let (a_release_tx, a_release_rx) = mpsc::channel::<()>();
        let lock_a = lock.clone();
        let a = std::thread::spawn(move || {
            with_mail_file_lock(&lock_a, 10_000, 2_000, || {
                let _ = a_holding_tx.send(());
                let _ = a_release_rx.recv();
            });
        });
        a_holding_rx.recv().expect("A holding");
        let text = fs::read_to_string(&lock).expect("A lock file");
        let rec: Value = serde_json::from_str(&text).expect("A lock json");
        let a_token = rec["token"].as_str().expect("A token").to_string();
        assert!(!a_token.is_empty());

        // Backdate A's timestamp so B's acquire sees a stale lock and
        // takes over (same pid — only the token differs).
        let stale = serde_json::json!({"pid": rec["pid"], "ts": 1, "token": a_token});
        fs::write(&lock, format!("{stale}\n")).expect("backdate A lock");

        let (b_holding_tx, b_holding_rx) = mpsc::channel::<()>();
        let (b_release_tx, b_release_rx) = mpsc::channel::<()>();
        let lock_b = lock.clone();
        let b = std::thread::spawn(move || {
            with_mail_file_lock(&lock_b, 10_000, 5_000, || {
                let _ = b_holding_tx.send(());
                let _ = b_release_rx.recv();
            });
        });
        b_holding_rx.recv().expect("B holding");
        let text = fs::read_to_string(&lock).expect("B lock file");
        let rec_b: Value = serde_json::from_str(&text).expect("B lock json");
        let b_token = rec_b["token"].as_str().expect("B token").to_string();
        assert_ne!(a_token, b_token, "each acquisition mints a fresh token");

        // A exits first: its release must leave B's lock untouched.
        let _ = a_release_tx.send(());
        a.join().expect("A thread");
        assert!(lock.exists(), "A must not delete successor B's lock");
        let text = fs::read_to_string(&lock).expect("lock after A exit");
        let rec_after: Value = serde_json::from_str(&text).expect("lock json after A");
        assert_eq!(rec_after["token"].as_str(), Some(b_token.as_str()));

        // B exits: its own release removes the file.
        let _ = b_release_tx.send(());
        b.join().expect("B thread");
        assert!(!lock.exists(), "B release removes its own lock");
    }

    /// Same takeover discipline for `with_log_lock` (the log lock):
    /// a negative stale window makes B steal A's file immediately;
    /// A's exit must not unlink B's file (token is the 3rd field).
    #[test]
    fn log_lock_release_keeps_successor_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join(".mail-log.lock");
        let (a_holding_tx, a_holding_rx) = mpsc::channel::<()>();
        let (a_release_tx, a_release_rx) = mpsc::channel::<()>();
        let lock_a = lock.clone();
        let a = std::thread::spawn(move || {
            let _ = with_log_lock(&lock_a, 5_000, 60_000, || {
                let _ = a_holding_tx.send(());
                let _ = a_release_rx.recv();
                Ok(())
            });
        });
        a_holding_rx.recv().expect("A holding log lock");
        let text_a = fs::read_to_string(&lock).expect("A log lock file");
        let a_token = text_a
            .lines()
            .next()
            .and_then(|l| l.split('\t').nth(2))
            .expect("A token field")
            .trim()
            .to_string();
        assert!(!a_token.is_empty());

        let (b_holding_tx, b_holding_rx) = mpsc::channel::<()>();
        let (b_release_tx, b_release_rx) = mpsc::channel::<()>();
        let lock_b = lock.clone();
        let b = std::thread::spawn(move || {
            let _ = with_log_lock(&lock_b, 5_000, -1, || {
                let _ = b_holding_tx.send(());
                let _ = b_release_rx.recv();
                Ok(())
            });
        });
        b_holding_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("B holding log lock");
        let _ = a_release_tx.send(());
        a.join().expect("A thread");
        assert!(
            lock.exists(),
            "A must not delete successor B's log lock"
        );
        let _ = b_release_tx.send(());
        b.join().expect("B thread");
        assert!(!lock.exists(), "B release removes its own log lock");
    }

    #[test]
    fn t856_leader_rule_anchor_tail_cadence_and_negative_cases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("ledger")).unwrap();
        let non_solo = "\
| 名字 | 职位 | 引擎 | 状态 | native_id |
| :--- | :--- | :--- | :--- | :--- |
| leader | leader | claude | 🟢闲 | sess-l |
| supervisor | supervisor | codex | 🟢闲 | sess-s |
";
        fs::write(root.join("ledger/roster.md"), non_solo).unwrap();

        // 1) Non-solo leader: silent on reads 1..=4, emits on 5th read
        let t0 = 1_700_000_000_000i64;
        for i in 0..4 {
            assert_eq!(
                leader_rule_anchor_tail(root, "leader", None, t0 + i * 1_000),
                None,
                "read {} should not emit anchor yet",
                i + 1
            );
        }
        let fifth = leader_rule_anchor_tail(root, "leader", None, t0 + 4_000)
            .expect("5th read must emit leader rule anchor");
        assert!(fifth.contains("[leader 红线锚点]"));
        assert!(fifth.contains("human 提问或要求详细时照常答"));

        // 2) Non-solo leader: emits again after >= 30 minutes even on 1st read
        assert_eq!(
            leader_rule_anchor_tail(root, "leader", None, t0 + 4_000 + 60_000),
            None
        );
        let after_30m = leader_rule_anchor_tail(
            root,
            "leader",
            None,
            t0 + 4_000 + LEADER_ANCHOR_INTERVAL_MS,
        )
        .expect("read after 30m must emit leader rule anchor");
        assert!(after_30m.contains("[leader 红线锚点]"));

        // 3) Negative case: supervisor NEVER receives leader anchor
        for i in 0..6 {
            assert_eq!(
                leader_rule_anchor_tail(root, "supervisor", None, t0 + i * 600_000),
                None,
                "supervisor must never receive leader anchor"
            );
        }

        // 4) Negative case: solo leader (0 active supervisors) NEVER receives non-solo anchor
        let solo_dir = tempfile::tempdir().expect("solo tempdir");
        fs::create_dir_all(solo_dir.path().join("ledger")).unwrap();
        let solo_roster = "\
| 名字 | 职位 | 引擎 | 状态 | native_id |
| :--- | :--- | :--- | :--- | :--- |
| leader | leader | claude | 🟢闲 | sess-l |
| supervisor | supervisor | codex | 停用 | sess-s |
";
        fs::write(solo_dir.path().join("ledger/roster.md"), solo_roster).unwrap();
        for i in 0..6 {
            assert_eq!(
                leader_rule_anchor_tail(solo_dir.path(), "leader", None, t0 + i * 600_000),
                None,
                "solo leader must not receive non-solo anchor"
            );
        }

        // 5) Negative case: missing roster.md returns None safely
        let no_roster = tempfile::tempdir().expect("no roster tempdir");
        assert_eq!(leader_rule_anchor_tail(no_roster.path(), "leader", None, t0), None);
    }

    #[test]
    fn t858_supervisor_subcli_owner_matches_seat_name_only_and_agy_tier6_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let panel = dir.path().join("panel");
        fs::create_dir_all(root.join("ledger")).unwrap();
        fs::create_dir_all(&panel).unwrap();
        let roster = "\
## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 |
|---|---|---|---|---|---|
| leader | leader | agy | t-leader | sid-l | 🟢闲 |
| supervisor | supervisor | agy | t-sup1 | sid-s1 | 🟢闲 |
| supervisor2 | supervisor | agy | t-sup2 | sid-s2 | 🟢闲 |

## subcli
| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| subcli1 | supervisor | supervisor | codex |  |  | 🟢 |  |
";
        fs::write(root.join("ledger/roster.md"), roster).unwrap();
        fs::write(
            panel.join("agent-default-runtime-settings.json"),
            r#"{"antigravity":{"subagentModel":"Gemini Helium"}}"#,
        )
        .unwrap();

        let letter = serde_json::json!({"id": "1", "from": "leader", "type": "query"});
        let t1 = supervisor_delegation_tail(&root, "supervisor", &letter, None).unwrap();
        let t2 = supervisor_delegation_tail(&root, "supervisor2", &letter, None).unwrap();
        assert_ne!(t1, t2, "supervisor2 must NOT inherit supervisor's subcli1 by role");

        // Tier 6 (agy, no subcli, not Orchestrator, concrete panel model) => 1-line hint
        let fake_home = dir.path().join("home");
        fs::create_dir_all(fake_home.join(".gemini/antigravity-cli/annotations")).unwrap();
        let hint = agy_subagent_soft_control_tail_with_env(
            &root, "supervisor2", None, Some("0"), Some(&panel.to_string_lossy()), None, Some(&fake_home.to_string_lossy()),
        )
        .expect("Tier 6 agy seat must get soft-control hint");
        assert!(hint.contains("Gemini Helium (High)"), "{hint}");
        assert!(!hint.contains('\n'), "hint must be 1 line");

        // Mid-session switch to Orchestrator via HOME/.gemini/antigravity-cli/annotations/<native_id>.pbtxt => None!
        fs::write(fake_home.join(".gemini/antigravity-cli/annotations/sid-s2.pbtxt"), "plan_execute:true\n").unwrap();
        assert_eq!(
            agy_subagent_soft_control_tail_with_env(
                &root, "supervisor2", None, Some("0"), Some(&panel.to_string_lossy()), None, Some(&fake_home.to_string_lossy()),
            ),
            None
        );
        fs::remove_file(fake_home.join(".gemini/antigravity-cli/annotations/sid-s2.pbtxt")).unwrap();

        // Tier 3 (has subcli) => None
        assert_eq!(
            agy_subagent_soft_control_tail_with_env(
                &root, "supervisor", None, Some("0"), Some(&panel.to_string_lossy()), None, Some(&fake_home.to_string_lossy()),
            ),
            None
        );
        // Tier 4 (Orchestrator via env) => None
        assert_eq!(
            agy_subagent_soft_control_tail_with_env(
                &root, "supervisor2", None, Some("1"), Some(&panel.to_string_lossy()), None, Some(&fake_home.to_string_lossy()),
            ),
            None
        );
        // Tier 5 (default / null panel model) => None
        fs::write(
            panel.join("agent-default-runtime-settings.json"),
            r#"{"antigravity":{"subagentModel":null}}"#,
        )
        .unwrap();
        assert_eq!(
            agy_subagent_soft_control_tail_with_env(
                &root, "supervisor2", None, Some("0"), Some(&panel.to_string_lossy()), None, Some(&fake_home.to_string_lossy()),
            ),
            None
        );
    }
}
