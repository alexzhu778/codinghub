//! `m1b`: 1:1 port of `scripts/mail/steps/lock.mjs` — delivery lock
//! (`.deliver.lock` TTL/renewal) and PTY phase/TTL labels (Stage 092 S1a).
//!
//! The JS cross-process mutex is a SQLite `BEGIN IMMEDIATE` section; this
//! port uses a real `flock(2)` file mutex on `<lock>.db` instead (no sqlite
//! dependency in this crate): identical critical-section semantics for the
//! synchronous `O_EXCL` write / stale-steal / token-checked release below.
//! TTL (120 s), steal race checks (inode + mtime), and token ownership
//! rules are preserved exactly. `acquire`/`renew`/`release` take an explicit
//! `now_ms`/`pid` instant (JS `ctx.now()`/`process.pid`) for testability.
//!
//! JS exports mirrored:
//! - `hasFreshDeliverLock` → [`has_fresh_deliver_lock`]
//! - `acquireDeliverLock` → [`acquire_deliver_lock`] /
//!   [`acquire_deliver_lock_async`]
//! - `releaseDeliverLockAsync` → [`release_deliver_lock_async`]
//! - `releaseDeliverLock` → [`release_deliver_lock`]
//! - `readDeliverLock` → [`read_deliver_lock`]
//! - `deliverLockFresh` → [`deliver_lock_fresh`]
//! - `deliverLockOwnerAlive` → [`deliver_lock_owner_alive`]
//! - `acquirePtyLockAsync` → [`acquire_pty_lock_async`]
//! - `releasePtyLockAsync` → [`release_pty_lock_async`]
//! - `renewLocks` → [`renew_locks`]
//! - `setMailPhaseLabelsAsync` → [`set_mail_phase_labels`]
//! - `clearTtlLabelAsync` → [`clear_ttl_label`]

use crate::hc::HcResult;
use crate::pty_lock::{self, AcquirePtyLockResult, HcRunner, ReleasePtyLockResult};
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/lock.mjs";

/// Delivery lock filename (per recipient, `O_EXCL`).
pub const DELIVER_LOCK_FILENAME: &str = ".deliver.lock";
/// Delivery lock TTL: 120 s (expired locks may be stolen).
pub const DELIVER_LOCK_TTL_MS: i64 = 120_000;
/// Lock renewal interval: 30 s.
pub const LOCK_RENEW_MS: i64 = 30_000;
/// Mail phase label (`preview|locked|manual_clear`, empty clears).
pub const MAIL_PHASE_LABEL: &str = "codinghub.mail_phase";
/// Mail phase deadline label (portal countdown; empty clears).
pub const MAIL_UNTIL_LABEL: &str = "codinghub.mail_until";
/// Async mutex timeout default (JS `withDeliverLockMutex` 2000 ms).
pub const DELIVER_LOCK_MUTEX_TIMEOUT_MS: u64 = 2_000;
/// Sync mutex busy timeout default (JS `withDeliverLockMutexSync` 150 ms).
pub const DELIVER_LOCK_SYNC_BUSY_TIMEOUT_MS: u64 = 150;

/// `work/mail/<role>/.deliver.lock` path.
pub fn deliver_lock_path(root: &Path, role: &str) -> PathBuf {
    root.join("work")
        .join("mail")
        .join(role)
        .join(DELIVER_LOCK_FILENAME)
}

/// Parsed delivery-lock record (`{pid, owner, token?, at, procStart?}`).
#[derive(Debug, Clone, PartialEq)]
pub struct DeliverLockRecord {
    /// Owner pid.
    pub pid: u32,
    /// Owner label (`courier`).
    pub owner: String,
    /// Acquisition/renewal instant (ms).
    pub at: i64,
    /// Ownership token when present.
    pub token: Option<String>,
    /// Owner process start time in clock ticks (`/proc/<pid>/stat` field 22),
    /// used to distinguish a live owner from a dead/reused PID (`C1498` #2).
    pub proc_start: Option<u64>,
}

/// Reads the delivery lock (JS `readDeliverLock`); unreadable ⇒ `None`.
pub fn read_deliver_lock(root: &Path, role: &str) -> Option<DeliverLockRecord> {
    let j: Value =
        serde_json::from_slice(&std::fs::read(deliver_lock_path(root, role)).ok()?).ok()?;
    if !j.is_object() {
        return None;
    }
    Some(DeliverLockRecord {
        pid: j.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
        owner: j
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        at: j.get("at").and_then(Value::as_i64).unwrap_or(0),
        token: j
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        proc_start: j.get("procStart").and_then(Value::as_u64),
    })
}

/// Freshness by timestamp only (JS `deliverLockFresh`).
pub fn deliver_lock_fresh(rec: &DeliverLockRecord, now_ms: i64) -> bool {
    now_ms - rec.at < DELIVER_LOCK_TTL_MS
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 only probes existence; pid is validated.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Reads `/proc/<pid>/stat` field 22 (`starttime` in clock ticks after boot).
/// Returns `None` if the process does not exist, is a zombie (`Z`/`X`), or
/// `/proc` is unavailable.
#[cfg(target_os = "linux")]
pub fn proc_start_ticks(pid: u32) -> Option<u64> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 1..)?.trim_start();
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    // After ')': state=0, ppid=1, ..., starttime=19 -> skip 18 more after state.
    fields.nth(18)?.parse::<u64>().ok()
}

#[cfg(not(target_os = "linux"))]
pub fn proc_start_ticks(_pid: u32) -> Option<u64> {
    None
}

/// Fresh timestamp + live pid + matching process start time (`C1498` #2):
/// a fresh lock whose owner died (or whose PID was recycled by another process)
/// counts as ownerless so recovery and lock acquisition can take over immediately.
pub fn deliver_lock_owner_alive(rec: &DeliverLockRecord, now_ms: i64) -> bool {
    if !deliver_lock_fresh(rec, now_ms) || rec.pid == 0 || !pid_alive(rec.pid) {
        return false;
    }
    if let Some(recorded_start) = rec.proc_start {
        return proc_start_ticks(rec.pid) == Some(recorded_start);
    }
    true
}

/// Whether a fresh delivery lock currently exists for `role` (JS
/// `hasFreshDeliverLock`; crash-recovery / stash-restore "in-flight" test).
pub fn has_fresh_deliver_lock(root: &Path, role: &str, now_ms: i64) -> bool {
    read_deliver_lock(root, role).is_some_and(|rec| deliver_lock_fresh(&rec, now_ms))
}

fn mutex_path(lock_file: &Path) -> PathBuf {
    let mut s = lock_file.as_os_str().to_owned();
    s.push(".db");
    PathBuf::from(s)
}

/// Cross-process mutex guard (flock held until drop/close).
pub struct FileMutexGuard {
    file: std::fs::File,
}

impl Drop for FileMutexGuard {
    fn drop(&mut self) {
        // SAFETY: fd is owned by this guard's file.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Runs `f` under the `<lock>.db` flock mutex with a bounded wait (JS
/// `withDeliverLockMutexSync` semantics; busy expiry ⇒
/// `Err("lock_mutex_timeout")`).
pub fn with_deliver_lock_mutex_sync<T>(
    lock_file: &Path,
    timeout_ms: u64,
    f: impl FnOnce() -> T,
) -> Result<T, String> {
    if let Some(parent) = lock_file.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(mutex_path(lock_file))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        // SAFETY: fd is owned by `file` for the whole loop.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        let code = err.raw_os_error();
        if code == Some(libc::EWOULDBLOCK) || code == Some(libc::EACCES) {
            if Instant::now() >= deadline {
                return Err("lock_mutex_timeout".to_string());
            }
            std::thread::sleep(Duration::from_millis(6));
            continue;
        }
        return Err(err.to_string());
    }
    let _guard = FileMutexGuard { file };
    Ok(f())
}

/// Async mutex (JS `withDeliverLockMutex`): blocking flock loop on the
/// blocking pool; timeout defaults are the caller's (JS 2000 ms).
pub async fn with_deliver_lock_mutex<T>(
    lock_file: PathBuf,
    timeout_ms: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || with_deliver_lock_mutex_sync(&lock_file, timeout_ms, f))
        .await
        .map_err(|e| format!("lock mutex task failed: {e}"))?
}

fn rand_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut buf)
        })
        .is_ok();
    if !ok {
        let n = (crate::hc::now_ms() as u64) ^ ((std::process::id() as u64) << 32);
        return format!("{n:016x}");
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn lock_token(pid: u32, now_ms: i64) -> String {
    format!("{pid}-{now_ms}-{}", rand_hex(12))
}

/// `acquire_deliver_lock` options.
#[derive(Debug, Clone, Copy)]
pub struct AcquireDeliverOpts {
    /// Mutex wait bound (JS async default 2000 ms).
    pub mutex_timeout_ms: u64,
}

impl Default for AcquireDeliverOpts {
    fn default() -> Self {
        Self {
            mutex_timeout_ms: DELIVER_LOCK_MUTEX_TIMEOUT_MS,
        }
    }
}

/// `acquire_deliver_lock` result (JS `{ ok, at?, token?, stole?, error? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct AcquireDeliverResult {
    /// Whether the lock was taken.
    pub ok: bool,
    /// Acquisition instant.
    pub at: Option<i64>,
    /// Ownership token.
    pub token: Option<String>,
    /// Whether an expired lock was stolen.
    pub stole: bool,
    /// `lock_busy` / `lock_steal_raced` / io message.
    pub error: Option<String>,
}

impl AcquireDeliverResult {
    fn fail(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            at: None,
            token: None,
            stole: false,
            error: Some(error.into()),
        }
    }
}

enum WriteErr {
    Exists,
    Msg(String),
}

fn try_write_lock(file: &Path, pid: u32, now_ms: i64) -> Result<(i64, String), WriteErr> {
    let token = lock_token(pid, now_ms);
    let mut payload = serde_json::json!({
        "pid": pid,
        "owner": "courier",
        "token": token,
        "at": now_ms
    });
    if let Some(ps) = proc_start_ticks(pid) {
        payload["procStart"] = serde_json::json!(ps);
    }
    let body = format!("{payload}\n");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
    {
        Ok(mut f) => match f.write_all(body.as_bytes()) {
            Ok(()) => Ok((now_ms, token)),
            Err(e) => Err(WriteErr::Msg(e.to_string())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(WriteErr::Exists),
        Err(e) => Err(WriteErr::Msg(e.to_string())),
    }
}

/// Takes the delivery lock (JS `acquireDeliverLock`): `O_EXCL` write of
/// `{pid, owner, token, at, procStart?}` under the mutex; an expired (TTL 120 s)
/// or dead-owner lock (PID gone or PID reused with different start time) may be
/// stolen after inode+mtime race revalidation. `now_ms` is the acquisition
/// instant (JS calls `ctx.now()` throughout one acquisition).
pub fn acquire_deliver_lock(
    root: &Path,
    role: &str,
    now_ms: i64,
    pid: u32,
    opts: &AcquireDeliverOpts,
) -> AcquireDeliverResult {
    if let Err(e) =
        codinghub_project::test_guard::assert_writable_root(root, "mail.deliverLock", None)
    {
        return AcquireDeliverResult::fail(e.to_string());
    }
    let file = deliver_lock_path(root, role);
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let inner =
        with_deliver_lock_mutex_sync(&file, opts.mutex_timeout_ms, || {
            match try_write_lock(&file, pid, now_ms) {
                Ok((at, token)) => AcquireDeliverResult {
                    ok: true,
                    at: Some(at),
                    token: Some(token),
                    stole: false,
                    error: None,
                },
                Err(WriteErr::Msg(e)) => AcquireDeliverResult::fail(e),
                Err(WriteErr::Exists) => {
                    let before = match std::fs::symlink_metadata(&file) {
                        Ok(m) => m,
                        Err(_) => return AcquireDeliverResult::fail("lock_steal_raced"),
                    };
                    let rec = read_deliver_lock(root, role);
                    if rec
                        .as_ref()
                        .is_some_and(|r| deliver_lock_owner_alive(r, now_ms))
                    {
                        return AcquireDeliverResult::fail("lock_busy");
                    }
                    let check = match std::fs::symlink_metadata(&file) {
                        Ok(m) => m,
                        Err(_) => return AcquireDeliverResult::fail("lock_steal_raced"),
                    };
                    if check.ino() != before.ino()
                        || check.modified().ok() != before.modified().ok()
                    {
                        return AcquireDeliverResult::fail("lock_steal_raced");
                    }
                    let stale_suffix = rand_hex(6);
                    let stale_tmp = file.with_file_name(format!(
                        "{}.stale-{pid}-{now_ms}-{stale_suffix}",
                        DELIVER_LOCK_FILENAME,
                    ));
                    if std::fs::rename(&file, &stale_tmp).is_err() {
                        return AcquireDeliverResult::fail("lock_steal_raced");
                    }
                    let _ = std::fs::remove_file(&stale_tmp);
                    match try_write_lock(&file, pid, now_ms) {
                        Ok((at, token)) => AcquireDeliverResult {
                            ok: true,
                            at: Some(at),
                            token: Some(token),
                            stole: true,
                            error: None,
                        },
                        Err(WriteErr::Exists) => AcquireDeliverResult::fail("lock_busy"),
                        Err(WriteErr::Msg(e)) => AcquireDeliverResult::fail(e),
                    }
                }
            }
        });
    match inner {
        Ok(r) => r,
        Err(e) => AcquireDeliverResult::fail(e),
    }
}

/// Async acquire (JS entry is async): blocking mutex work on the pool.
pub async fn acquire_deliver_lock_async(
    root: PathBuf,
    role: String,
    now_ms: i64,
    pid: u32,
    mutex_timeout_ms: u64,
) -> AcquireDeliverResult {
    let opts = AcquireDeliverOpts { mutex_timeout_ms };
    tokio::task::spawn_blocking(move || acquire_deliver_lock(&root, &role, now_ms, pid, &opts))
        .await
        .unwrap_or_else(|e| AcquireDeliverResult::fail(format!("acquire task failed: {e}")))
}

/// `release_deliver_lock` result (JS `{ ok, released, mismatch?, error? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseDeliverResult {
    /// Whether the release critical section ran cleanly.
    pub ok: bool,
    /// Whether our lock file was removed.
    pub released: bool,
    /// Our pid/token no longer owns the file (never delete others' locks).
    pub mismatch: bool,
    /// IO error when `ok` is false.
    pub error: Option<String>,
}

fn release_critical(
    root: &Path,
    role: &str,
    file: &Path,
    pid: u32,
    expected_token: Option<&str>,
) -> ReleaseDeliverResult {
    let Some(rec) = read_deliver_lock(root, role) else {
        return ReleaseDeliverResult {
            ok: true,
            released: false,
            mismatch: false,
            error: None,
        };
    };
    let token_mismatch =
        expected_token.is_some() && rec.token.is_some() && rec.token.as_deref() != expected_token;
    if rec.pid != pid || token_mismatch {
        return ReleaseDeliverResult {
            ok: true,
            released: false,
            mismatch: true,
            error: None,
        };
    }
    match std::fs::remove_file(file) {
        Ok(()) => ReleaseDeliverResult {
            ok: true,
            released: true,
            mismatch: false,
            error: None,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ReleaseDeliverResult {
            ok: true,
            released: false,
            mismatch: false,
            error: None,
        },
        Err(e) => ReleaseDeliverResult {
            ok: false,
            released: false,
            mismatch: false,
            error: Some(e.to_string()),
        },
    }
}

/// Synchronous release (JS `releaseDeliverLock`): deletes only our own
/// pid's lock (and token when given); sync callers pass the 150 ms busy
/// timeout, async callers 2000 ms.
pub fn release_deliver_lock(
    root: &Path,
    role: &str,
    pid: u32,
    expected_token: Option<&str>,
    mutex_timeout_ms: u64,
) -> ReleaseDeliverResult {
    if let Err(e) =
        codinghub_project::test_guard::assert_writable_root(root, "mail.deliverLock", None)
    {
        return ReleaseDeliverResult {
            ok: false,
            released: false,
            mismatch: false,
            error: Some(e.to_string()),
        };
    }
    let file = deliver_lock_path(root, role);
    let parent_missing = file.parent().is_some_and(|p| !p.exists());
    if parent_missing {
        return ReleaseDeliverResult {
            ok: true,
            released: false,
            mismatch: false,
            error: None,
        };
    }
    match with_deliver_lock_mutex_sync(&file, mutex_timeout_ms, || {
        release_critical(root, role, &file, pid, expected_token)
    }) {
        Ok(r) => r,
        Err(e) => ReleaseDeliverResult {
            ok: false,
            released: false,
            mismatch: false,
            error: Some(e),
        },
    }
}

/// Async release (JS `releaseDeliverLockAsync`): same critical section on
/// the blocking pool.
pub async fn release_deliver_lock_async(
    root: PathBuf,
    role: String,
    pid: u32,
    expected_token: Option<String>,
    mutex_timeout_ms: u64,
) -> ReleaseDeliverResult {
    tokio::task::spawn_blocking(move || {
        release_deliver_lock(
            &root,
            &role,
            pid,
            expected_token.as_deref(),
            mutex_timeout_ms,
        )
    })
    .await
    .unwrap_or_else(|e| ReleaseDeliverResult {
        ok: false,
        released: false,
        mismatch: false,
        error: Some(format!("release task failed: {e}")),
    })
}

/// Hangs PTY lock labels through the runner (JS `acquirePtyLockAsync`
/// labels; sanitization/fallback live in `pty_lock::acquire_pty_lock`).
pub fn acquire_pty_lock_labels(
    runner: &dyn HcRunner,
    term: &str,
    reason: &str,
    message: &str,
    ttl_ms: Option<u64>,
    now_ms: i64,
) -> AcquirePtyLockResult {
    pty_lock::acquire_pty_lock(runner, term, reason, message, ttl_ms, now_ms)
}

/// Async PTY lock acquisition on the blocking pool (JS `acquirePtyLockAsync`).
pub async fn acquire_pty_lock_async(
    runner: Arc<dyn HcRunner>,
    term: String,
    reason: String,
    message: String,
    ttl_ms: Option<u64>,
    now_ms: i64,
) -> AcquirePtyLockResult {
    let reason_for_task = reason.clone();
    tokio::task::spawn_blocking(move || {
        pty_lock::acquire_pty_lock(&*runner, &term, &reason_for_task, &message, ttl_ms, now_ms)
    })
    .await
    .unwrap_or_else(|e| AcquirePtyLockResult {
        ok: false,
        reason,
        message: String::new(),
        locked_at: now_ms,
        result: HcResult {
            status: 1,
            out: String::new(),
            err: format!("acquire task failed: {e}"),
            error: Some(format!("acquire task failed: {e}")),
        },
    })
}

/// Clears PTY lock labels (JS `releasePtyLockAsync` labels).
pub fn release_pty_lock_labels(runner: &dyn HcRunner, term: &str) -> ReleasePtyLockResult {
    pty_lock::release_pty_lock(runner, term)
}

/// Async PTY lock release on the blocking pool (JS `releasePtyLockAsync`).
pub async fn release_pty_lock_async(
    runner: Arc<dyn HcRunner>,
    term: String,
) -> ReleasePtyLockResult {
    tokio::task::spawn_blocking(move || pty_lock::release_pty_lock(&*runner, &term))
        .await
        .unwrap_or_else(|e| ReleasePtyLockResult {
            ok: false,
            result: HcResult {
                status: 1,
                out: String::new(),
                err: format!("release task failed: {e}"),
                error: Some(format!("release task failed: {e}")),
            },
        })
}

/// Renewal state for [`renew_locks`] (JS `lockState`).
#[derive(Debug, Clone, PartialEq)]
pub struct RenewState {
    /// Last renewal instant (ms).
    pub last_renew_ms: i64,
    /// Ownership token from acquisition.
    pub token: Option<String>,
}

/// PTY lock parameters refreshed alongside delivery-lock renewal.
#[derive(Debug, Clone, PartialEq)]
pub struct PtyLockParams {
    /// Lock reason.
    pub reason: String,
    /// Lock message.
    pub message: String,
    /// Lock TTL.
    pub ttl_ms: Option<u64>,
}

/// Renews locks every 30 s (JS `renewLocks`): only rewrites `{at}` when due
/// and still ours (pid + token match under the mutex, atomic tmp+rename);
/// a hanging PTY lock is re-stamped alongside. Returns whether renewal
/// matched (`false` = not due / not ours / mutex busy).
#[allow(clippy::too_many_arguments)]
pub fn renew_locks(
    runner: &dyn HcRunner,
    root: &Path,
    role: &str,
    state: &mut RenewState,
    term: Option<&str>,
    pty: Option<&PtyLockParams>,
    now_ms: i64,
    pid: u32,
) -> bool {
    if now_ms - state.last_renew_ms < LOCK_RENEW_MS {
        return false;
    }
    if codinghub_project::test_guard::assert_writable_root(root, "mail.deliverLock", None).is_err()
    {
        return false;
    }
    let file = deliver_lock_path(root, role);
    let expected_token = state.token.clone();
    let matched = with_deliver_lock_mutex_sync(&file, DELIVER_LOCK_MUTEX_TIMEOUT_MS, || {
        let Some(cur) = read_deliver_lock(root, role) else {
            return false;
        };
        if cur.pid != pid {
            return false;
        }
        if let (Some(want), Some(have)) = (&expected_token, &cur.token)
            && want != have
        {
            return false;
        }
        state.last_renew_ms = now_ms;
        let renew_suffix = rand_hex(4);
        let tmp = file.with_file_name(format!(
            "{}.tmp-{pid}-{now_ms}-{renew_suffix}",
            DELIVER_LOCK_FILENAME,
        ));
        let mut body = serde_json::json!({
            "pid": pid, "owner": "courier", "at": now_ms,
        });
        if let Some(t) = &cur.token {
            body["token"] = Value::String(t.clone());
        }
        if let Some(ps) = cur.proc_start.or_else(|| proc_start_ticks(pid)) {
            body["procStart"] = serde_json::json!(ps);
        }
        // Renewal failure never blocks delivery (TTL 120 s still has slack).
        let write_ok = std::fs::write(&tmp, format!("{body}\n"))
            .and_then(|()| std::fs::rename(&tmp, &file))
            .is_ok();
        if !write_ok {
            let _ = std::fs::remove_file(&tmp);
        }
        true
    })
    .unwrap_or(false);
    if !matched {
        return false;
    }
    if let (Some(term), Some(pty)) = (term, pty) {
        let _ =
            acquire_pty_lock_labels(runner, term, &pty.reason, &pty.message, pty.ttl_ms, now_ms);
    }
    true
}

/// Sets mail phase labels (JS `setMailPhaseLabelsAsync`): empty phase
/// clears both labels; otherwise `mail_until` carries the deadline ms.
pub fn set_mail_phase_labels(
    runner: &dyn HcRunner,
    term: &str,
    phase: &str,
    until_ms: i64,
) -> HcResult {
    let until_val = if phase.is_empty() {
        String::new()
    } else {
        until_ms.to_string()
    };
    runner.hc(
        &[
            "label".to_string(),
            term.to_string(),
            format!("{MAIL_PHASE_LABEL}={phase}"),
            format!("{MAIL_UNTIL_LABEL}={until_val}"),
        ],
        15_000,
    )
}

/// Clears only the PTY TTL label (JS `clearTtlLabelAsync`; kept separate
/// from the three-label release to preserve the legacy label list).
pub fn clear_ttl_label(runner: &dyn HcRunner, term: &str) -> HcResult {
    runner.hc(
        &[
            "label".to_string(),
            term.to_string(),
            format!("{}=", pty_lock::PTY_LOCK_TTL_LABEL),
        ],
        15_000,
    )
}
