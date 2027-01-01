//! Rotate lock file, lifecycle label, stale-blocker cleanup and
//! mail plumbing (rotate.mjs:382-442, 456-620, 803-1100, 1596-1630).
//!
//! The mail-queue helpers in this module (`list_queue`,
//! `read_mail_record`, `transition_mail`, `enqueue_mail_record`,
//! `migrate_legacy_handoffs`, `kick_mail_file`,
//! `reset_seat_notifications_on_session_change`) are thin signature
//! adapters over the settled `codinghub-mail` bottom layer
//! (`codinghub_mail::mail`) since C1448 §2 — no hand-rolled queue,
//! transition, enqueue, log, stash or legacy-migration logic lives
//! here anymore. Courier kicks that need live delivery go through
//! the mandatory `MailSender` gateway (never `codinghub_mail::flow`
//! or `steps::dispatch`, per the C1456 interface boundary).

use super::*;
use crate::error::{internal, invalid_params};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};

/// I-090 rotate.log truncation threshold (JS `ROTATE_LOG_MAX_BYTES`).
pub const ROTATE_LOG_MAX_BYTES: u64 = 262_144;
/// I-090 rotate.log tail retention (JS `ROTATE_LOG_TAIL_BYTES`).
pub const ROTATE_LOG_TAIL_BYTES: usize = 131_072;

// ---------------------------------------------------------------------------
// Lock file
// ---------------------------------------------------------------------------

fn lock_path(root: &Path, role: &str) -> Result<PathBuf, codinghub_rpc_types::CoreRpcError> {
    Ok(handoff::get_handoff_dir(root, role)?.join(ROTATE_LOCK_FILENAME))
}

/// JS `readRotateLock(root, role)` (rotate.mjs:861): JSON object with
/// integer `pid` and string `phase`, else `None`.
pub fn read_rotate_lock(root: &Path, role: &str) -> Option<Value> {
    let file = lock_path(root, role).ok()?;
    let text = std::fs::read_to_string(file).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    let pid_ok = obj.get("pid").is_some_and(|v| {
        v.as_i64().is_some()
            || v.as_u64().is_some()
            || v.as_f64().is_some_and(|f| f.fract() == 0.0 && f.is_finite())
    });
    let phase_ok = obj.get("phase").is_some_and(Value::is_string);
    if pid_ok && phase_ok {
        Some(value)
    } else {
        None
    }
}

/// Atomic text write for rotate-owned files (JS `atomicWriteText`,
/// rotate.mjs:847): test-guard assert, mkdir parent, tmp+rename.
/// Implemented with the crate's `0600` atomic writer.
pub fn atomic_write_text(
    file: &Path,
    text: &str,
) -> Result<(), codinghub_rpc_types::CoreRpcError> {
    codinghub_project::test_guard::assert_writable_root(file, "rotate.atomicWrite", None)?;
    crate::traits::atomic_write_0600(file, text)
}

/// JS `writeRotateLock(root, role, patch)` (rotate.mjs:876): merge
/// patch over the existing lock (or patch as the whole lock),
/// pretty-write with trailing newline, return the merged lock.
pub fn write_rotate_lock(
    root: &Path,
    role: &str,
    patch: &Value,
) -> Result<Value, codinghub_rpc_types::CoreRpcError> {
    codinghub_project::test_guard::assert_writable_root(root, "rotate.writeLock", None)?;
    let mut next = read_rotate_lock(root, role).unwrap_or_else(|| Value::Object(Map::new()));
    if let (Some(dst), Some(src)) = (next.as_object_mut(), patch.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let json = serde_json::to_string_pretty(&next)
        .map_err(|e| internal(format!("writeRotateLock 序列化失败: {e}")))?;
    atomic_write_text(&lock_path(root, role)?, &format!("{json}\n"))?;
    Ok(next)
}

/// JS `deleteRotateLock(root, role)` (internal, rotate.mjs:883).
pub fn delete_rotate_lock(root: &Path, role: &str) -> bool {
    if codinghub_project::test_guard::assert_writable_root(root, "rotate.deleteLock", None).is_err() {
        return false;
    }
    match lock_path(root, role) {
        Ok(p) => std::fs::remove_file(p).is_ok(),
        Err(_) => false,
    }
}

/// Read the raw lock JSON object without the pid/phase validation
/// (finalize-failed-surgery prev-lock read, rotate.mjs:931).
pub fn read_rotate_lock_raw(root: &Path, role: &str) -> Option<Value> {
    let file = lock_path(root, role).ok()?;
    let text = std::fs::read_to_string(file).ok()?;
    serde_json::from_str(&text).ok()
}

/// Legacy lock-caller marker keys (C1484 §3): historical writers
/// recorded the initiating caller outside the authoritative
/// `caller` credential — `watchdogInternal: true`, the snake-case
/// twin, or `origin: "watchdog"`. New caller writes always remove
/// these keys so a later writer (e.g. a human retry after a
/// watchdog launch) is the sole, unambiguous initiator.
pub(crate) const LOCK_CALLER_LEGACY_MARKER_KEYS: &[&str] =
    &["watchdogInternal", "watchdog_internal", "origin"];

fn lock_watchdog_marker_true(obj: &Map<String, Value>, key: &str) -> bool {
    matches!(obj.get(key), Some(Value::Bool(true)))
        || matches!(
            obj.get(key).and_then(Value::as_str),
            Some(s) if s.trim().eq_ignore_ascii_case("true")
        )
}

/// The single authoritative lock-caller parser (C1484 §3): resolve
/// the initiating caller recorded in a `.rotate.lock` value across
/// every historical spelling, so no consumer (detached worker,
/// core entrypoint) re-implements its own field guesses:
///
/// 1. the `caller` credential — a bare role string (`"human"`) or
///    the object written by `rotate_caller_to_lock_value`
///    (`{role, inHc, position, isSubcli, isExternal}`; the legacy
///    `name`/`from` role keys are accepted too);
/// 2. a `caller` object carrying `watchdogInternal: true`;
/// 3. top-level `watchdogInternal: true` (or its snake-case twin);
/// 4. top-level `origin: "watchdog"` (any other non-empty `origin`
///    string is taken as the caller role verbatim).
///
/// An unparsable `caller` value (null/empty) falls through to the
/// legacy markers instead of masking them. `None` when the lock is
/// not an object or records no initiator at all.
pub fn rotate_lock_caller(lock: &Value) -> Option<RotateCaller> {
    let obj = lock.as_object()?;
    if let Some(caller_value) = obj.get("caller") {
        if let Some(mut caller) = super::rotate_caller_from_lock_value(caller_value) {
            if caller.role == "watchdog" && caller.position.is_none() {
                caller.position = Some("watchdog".to_string());
            }
            return Some(caller);
        }
        if let Some(caller_obj) = caller_value.as_object()
            && lock_watchdog_marker_true(caller_obj, "watchdogInternal")
        {
            return Some(RotateCaller::watchdog_internal());
        }
    }
    if lock_watchdog_marker_true(obj, "watchdogInternal")
        || lock_watchdog_marker_true(obj, "watchdog_internal")
    {
        return Some(RotateCaller::watchdog_internal());
    }
    if let Some(origin) = obj
        .get("origin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if origin.eq_ignore_ascii_case("watchdog") {
            return Some(RotateCaller::watchdog_internal());
        }
        return Some(RotateCaller {
            role: origin.to_string(),
            in_hc: false,
            position: None,
            is_subcli: false,
            is_external: false,
        });
    }
    None
}

/// Read the recorded initiator for `role`'s lock file via the
/// unified [`rotate_lock_caller`] parser (validated lock first,
/// raw JSON object as fallback so a pid/phase-less historical lock
/// still yields its caller; corrupt JSON yields `None`).
pub fn read_rotate_lock_caller(root: &Path, role: &str) -> Option<RotateCaller> {
    let lock = read_rotate_lock(root, role).or_else(|| read_rotate_lock_raw(root, role))?;
    rotate_lock_caller(&lock)
}

/// Strictly read and parse the existing lock file for credential
/// writes (C1484 §2): the file must exist, be non-empty valid JSON
/// object text, and carry a valid numeric `pid` plus string
/// `phase` (the same shape [`read_rotate_lock`] accepts). Any
/// deviation — missing, empty, corrupt JSON, non-object, or a
/// residual lock holding only credential fields — is an error and
/// the caller must not write anything (in particular never a
/// residual `{workerNonce, caller}`-only lock) nor spawn the
/// detached worker.
pub fn strict_read_rotate_lock(
    root: &Path,
    role: &str,
) -> Result<Value, codinghub_rpc_types::CoreRpcError> {
    let file = lock_path(root, role)?;
    let text = std::fs::read_to_string(&file).map_err(|e| {
        internal(format!(
            "rotate lock 缺失或不可读（{}），拒绝写入凭证：{e}",
            file.display()
        ))
    })?;
    if text.trim().is_empty() {
        return Err(internal(
            "rotate lock 为空，拒绝写入凭证（不生成残锁）".to_string(),
        ));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| internal(format!("rotate lock JSON 损坏，拒绝写入凭证：{e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| internal("rotate lock 不是 JSON 对象，拒绝写入凭证".to_string()))?;
    let pid_ok = obj.get("pid").is_some_and(|v| {
        v.as_i64().is_some()
            || v.as_u64().is_some()
            || v.as_f64().is_some_and(|f| f.fract() == 0.0 && f.is_finite())
    });
    let phase_ok = obj.get("phase").is_some_and(Value::is_string);
    if !pid_ok || !phase_ok {
        return Err(internal(
            "rotate lock 缺有效 pid/phase，拒绝写入凭证（不生成残锁）".to_string(),
        ));
    }
    Ok(value)
}

/// Write a complete lock value atomically (pretty JSON + trailing
/// newline), returning the value written (C1484 §2/§3 helper for
/// strict-read → mutate → write-whole credential updates).
pub fn write_rotate_lock_value(
    root: &Path,
    role: &str,
    value: &Value,
) -> Result<Value, codinghub_rpc_types::CoreRpcError> {
    codinghub_project::test_guard::assert_writable_root(
        root,
        "rotate.writeLockValue",
        None,
    )?;
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| internal(format!("writeRotateLockValue 序列化失败: {e}")))?;
    atomic_write_text(&lock_path(root, role)?, &format!("{json}\n"))?;
    Ok(value.clone())
}

/// Apply a new lock caller in memory (C1484 §3): later writer
/// wins — every legacy initiator marker
/// ([`LOCK_CALLER_LEGACY_MARKER_KEYS`]) is removed and the
/// authoritative `caller` credential is replaced, so no stale
/// `watchdogInternal`/`origin` survives a human overwrite.
pub fn apply_rotate_lock_caller(lock: &mut Value, caller: &RotateCaller) {
    if let Some(obj) = lock.as_object_mut() {
        for key in LOCK_CALLER_LEGACY_MARKER_KEYS {
            obj.remove(*key);
        }
        obj.insert(
            "caller".to_string(),
            super::rotate_caller_to_lock_value(caller),
        );
    }
}

/// Overwrite the lock-file initiator for `role` (C1484 §3): the
/// existing lock is strictly read first ([`strict_read_rotate_lock`]
/// — a missing/empty/corrupt lock is an error, never a freshly
/// invented caller-only file), then the new caller replaces the
/// old one with all legacy markers cleared
/// ([`apply_rotate_lock_caller`]) and the whole lock is written
/// back atomically. Returns the merged lock.
pub fn write_rotate_lock_caller(
    root: &Path,
    role: &str,
    caller: &RotateCaller,
) -> Result<Value, codinghub_rpc_types::CoreRpcError> {
    let mut lock = strict_read_rotate_lock(root, role)?;
    apply_rotate_lock_caller(&mut lock, caller);
    write_rotate_lock_value(root, role, &lock)
}

/// JS `appendRotateLog(root, role, tag, detail)` (rotate.mjs:826):
/// append one line to `rotate.log`, truncating to the tail when the
/// file exceeds 256 KiB; any failure is swallowed (`false`).
pub fn append_rotate_log(root: &Path, role: &str, tag: &str, detail: &str) -> bool {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let dir = handoff::get_handoff_dir(root, role)?;
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(ROTATE_LOG_FILENAME);
        if let Ok(meta) = std::fs::metadata(&file)
            && meta.len() > ROTATE_LOG_MAX_BYTES {
                let start = meta.len() - ROTATE_LOG_TAIL_BYTES as u64;
                let mut f = std::fs::File::open(&file)?;
                use std::io::{Read, Seek, SeekFrom};
                f.seek(SeekFrom::Start(start))?;
                let mut buf = vec![0u8; ROTATE_LOG_TAIL_BYTES];
                let n = f.read(&mut buf)?;
                buf.truncate(n);
                std::fs::write(&file, &buf)?;
            }
        let ts = crate::traits::millis_to_iso(crate::traits::now_ms());
        let mut f = std::fs::OpenOptions::new().append(true).create(true).open(&file)?;
        writeln!(f, "{ts} [{role}] {tag}: {detail}")?;
        Ok(())
    })();
    result.is_ok()
}

// ---------------------------------------------------------------------------
// Lock-owner pid verification + termination (rotate.mjs:382-442)
// ---------------------------------------------------------------------------

/// Process start time (field 22 of `/proc/<pid>/stat`, clock ticks
/// since boot) as a decimal string (C1448 §1: PID-reuse guard tied
/// to the lock's recorded `startTime`).
pub fn proc_start_time(pid: i64, proc_root: &Path) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let rp = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rp + 2..].split_whitespace().collect();
    // After comm, tokens start at field 3 (`state`); starttime is
    // field 22 overall -> index 19 here.
    fields.get(19).map(|s| s.trim().to_string())
}

/// Start time of the current process under `proc_root` (used when
/// this process stamps its own lock ownership).
pub fn current_self_start_time(proc_root: &Path) -> Option<String> {
    proc_start_time(std::process::id() as i64, proc_root)
}

/// The lock's recorded worker `startTime` (string or number form).
pub fn lock_start_time(lock: &Value) -> Option<String> {
    match lock.get("startTime") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// Strict lock-owner identity check (C1448 §1): cmdline must name
/// the legacy `rotate.mjs` or the Rust detached worker
/// (`rotate-worker`), and when `expected_start` is present the
/// live `/proc/<pid>/stat` starttime must match it exactly.
pub fn is_rotate_lock_pid_match_at(
    pid: i64,
    proc_root: &Path,
    expected_start: Option<&str>,
) -> bool {
    if pid <= 0 || pid == std::process::id() as i64 {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("cmdline")) else {
        return false;
    };
    let cmdline = raw.replace('\0', " ");
    let named = regex::Regex::new(r"\brotate\.mjs\b|\brotate-worker\b")
        .map(|re| re.is_match(cmdline.trim()))
        .unwrap_or(false);
    if !named {
        return false;
    }
    match expected_start.filter(|s| !s.trim().is_empty()) {
        None => true,
        Some(expected) => proc_start_time(pid, proc_root).as_deref() == Some(expected.trim()),
    }
}

/// JS `isRotateLockPidMatch(pid, procRoot)` (rotate.mjs:382),
/// extended (C1448 §1) to also recognise the Rust detached worker
/// subcommand name `rotate-worker`; own pid never matches.
pub fn is_rotate_lock_pid_match(pid: i64, proc_root: &Path) -> bool {
    is_rotate_lock_pid_match_at(pid, proc_root, None)
}

/// Soft starttime check for liveness decisions: a recorded
/// `startTime` that is readable and different proves PID reuse
/// (not alive); an absent/unreadable stat cannot prove reuse.
pub fn lock_pid_start_matches(lock: &Value, proc_root: &Path) -> bool {
    let Some(expected) = lock_start_time(lock) else {
        return true;
    };
    let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
    match proc_start_time(pid, proc_root) {
        Some(current) => current == expected,
        None => true,
    }
}

/// Whether a surgery is already running for this seat (C1464 §3 /
/// C1467 §2): a rotate lock in an active phase whose owner pid is
/// alive, is not this process, and has not been reused (recorded
/// starttime still matches). Used to refuse double-launch
/// (`rotate_in_progress`) instead of spawning a second surgery.
pub fn is_active_rotate_phase(phase: &str) -> bool { matches!(phase, "preparing" | "switching" | "cutover_roster" | "awaiting_new") }
pub fn is_switch_deadlock_phase(phase: &str) -> bool { matches!(phase, "switching" | "cutover_roster" | "awaiting_new") }
pub fn surgery_in_progress(root: &Path, role: &str, proc_root: &Path) -> bool {
    let Some(lock) = read_rotate_lock(root, role) else { return false };
    if !is_active_rotate_phase(lock.get("phase").and_then(Value::as_str).unwrap_or("")) { return false; }
    let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
    if pid <= 0 || pid == std::process::id() as i64 {
        return false;
    }
    crate::revive::is_pid_alive(pid, proc_root) && lock_pid_start_matches(&lock, proc_root)
}

/// Filename of the per-seat `flock` lock file inside the seat's
/// handoff dir (C1490 §I.1): one fixed file per seat, `flock`ed
/// exclusively (`LOCK_EX | LOCK_NB`). The file is never deleted —
/// when the holder dies the kernel releases the lock, so no
/// pid-liveness guessing can ever hand the seat to two surgeries.
pub const ROTATE_FLOCK_FILENAME: &str = ".rotate.flock";

/// Environment variable carrying the inherited flock fd number to
/// the detached worker (C1490 §I.3): the launcher clears
/// `FD_CLOEXEC` on its flock fd just before spawning, passes the
/// number via `--lock-fd <fd>` and this env var, and the worker
/// sets `FD_CLOEXEC` back immediately on startup so neither the
/// AI it launches nor any `hc` child can inherit the lock.
pub const ROTATE_LOCK_FD_ENV: &str = "CODINGHUB_ROTATE_LOCK_FD";

/// RAII owner of the per-seat `flock` (C1490 §I.1). Dropping the
/// guard unlocks and closes the fd; the lock *file* itself is
/// never removed.
pub struct RotateFlockGuard {
    file: Option<std::fs::File>,
    path: PathBuf,
}

impl RotateFlockGuard {
    /// Lock file path for `role` under `root`.
    pub fn path(root: &Path, role: &str) -> Result<PathBuf, String> {
        handoff::get_handoff_dir(root, role)
            .map(|d| d.join(ROTATE_FLOCK_FILENAME))
            .map_err(|e| e.message.clone())
    }

    fn from_file(file: std::fs::File, path: PathBuf) -> Self {
        Self { file: Some(file), path }
    }

    /// Adopt an fd inherited from the launcher process (C1490
    /// §I.3): the fd refers to the very same open file description
    /// the launcher flocked, so the lock transfers with zero gap.
    /// `FD_CLOEXEC` is set back immediately so no descendant the
    /// worker launches can inherit the lock.
    pub fn adopt_fd(fd: i32, path: PathBuf) -> Self {
        set_fd_cloexec(fd, true);
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        Self::from_file(file, path)
    }

    /// This guard's raw fd (`-1` when already disarmed).
    pub fn fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        self.file.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1)
    }

    /// Path of the underlying lock file.
    pub fn lock_path(&self) -> &Path {
        &self.path
    }

    /// Clear `FD_CLOEXEC` so the next spawned child inherits this
    /// fd at the same number (C1490 §I.3 handoff).
    pub fn clear_cloexec(&self) {
        if self.fd() >= 0 {
            set_fd_cloexec(self.fd(), false);
        }
    }

    /// Set `FD_CLOEXEC` so no descendant inherits this fd.
    pub fn set_cloexec(&self) {
        if self.fd() >= 0 {
            set_fd_cloexec(self.fd(), true);
        }
    }
}

impl Drop for RotateFlockGuard {
    fn drop(&mut self) {
        // Deliberately NO explicit `LOCK_UN`: an flock is tied to
        // the open file description, so unlocking through this
        // fd would also release a handed-off child's inherited
        // copy (C1490 §I.3 seamless transfer). Closing our fd
        // (the `File` field drops right after) releases the lock
        // only when the *last* duplicate fd closes. The lock
        // *file* is likewise never deleted: deleting it would
        // let a second launcher create a fresh inode and flock
        // that instead, splitting the lock domain.
    }
}

fn set_fd_cloexec(fd: i32, on: bool) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return;
        }
        let next = if on {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        libc::fcntl(fd, libc::F_SETFD, next);
    }
}

fn flock_try_lock(file: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Non-blocking `flock` acquisition for `role` (C1490 §I.1):
/// `Ok(Some(guard))` when the seat lock was taken, `Ok(None)` when
/// a live holder owns it (the caller reports
/// `rotate_in_progress`), `Err(..)` on I/O / test-guard failure.
pub fn try_acquire_rotate_flock(
    root: &Path,
    role: &str,
) -> Result<Option<RotateFlockGuard>, String> {
    let path = RotateFlockGuard::path(root, role)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("rotate flock dir create failed: {e}"))?;
    }
    codinghub_project::test_guard::assert_writable_root(root, "rotate.flock", None)
        .map_err(|e| e.message.clone())?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("rotate flock open failed: {e}"))?;
    if flock_try_lock(&file) {
        Ok(Some(RotateFlockGuard::from_file(file, path)))
    } else {
        Ok(None)
    }
}

/// Options for [`acquire_rotate_flock_with_force`] (C1490 §I.4):
/// SIGTERM grace (default 7s), then SIGKILL grace (default 5s).
#[derive(Clone)]
pub struct RotateFlockForceOpts {
    /// Proc root (default `/proc`).
    pub proc_root: Option<PathBuf>,
    /// Signal sender override.
    pub signal_pid: Option<SignalPidFn>,
    /// Sleep override.
    pub sleep_fn: Option<SleepFn>,
    /// SIGTERM grace ms before SIGKILL escalation (default 7000).
    pub term_wait_ms: i64,
    /// Post-SIGKILL grace ms while polling for the lock (default 5000).
    pub kill_wait_ms: i64,
}

impl Default for RotateFlockForceOpts {
    fn default() -> Self {
        Self {
            proc_root: None,
            signal_pid: None,
            sleep_fn: None,
            term_wait_ms: 7_000,
            kill_wait_ms: 5_000,
        }
    }
}

/// The lock-recorded owner pid when it is provably the process
/// that wrote the lock (cmdline matches the rotate worker / legacy
/// `rotate.mjs`, or the recorded `startTime` still matches the
/// live process) — the only pid a force takeover may signal.
fn flock_owner_signalable(root: &Path, role: &str, proc_root: &Path) -> Option<i64> {
    let lock = read_rotate_lock(root, role)?;
    let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
    if pid <= 0 || pid == std::process::id() as i64 {
        return None;
    }
    if is_rotate_lock_pid_match_at(pid, proc_root, lock_start_time(&lock).as_deref()) {
        return Some(pid);
    }
    if let Some(expected) = lock_start_time(&lock)
        && proc_start_time(pid, proc_root).as_deref() == Some(expected.as_str())
    {
        return Some(pid);
    }
    None
}

/// Force-takeover `flock` acquisition (C1490 §I.4): when the lock
/// is busy, signal the lock-recorded owner SIGTERM, poll the
/// non-blocking flock up to `term_wait_ms`, then SIGKILL and keep
/// polling up to `kill_wait_ms`. The lock is only ever handed out
/// *after* the flock is really held; `Ok(None)` means the holder
/// never released (report `rotate_in_progress`).
pub fn acquire_rotate_flock_with_force(
    root: &Path,
    role: &str,
    opts: &RotateFlockForceOpts,
) -> Result<Option<RotateFlockGuard>, String> {
    if let Some(guard) = try_acquire_rotate_flock(root, role)? {
        return Ok(Some(guard));
    }
    let proc_root = opts
        .proc_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let signal = |pid: i64, sig: &str| -> bool {
        match &opts.signal_pid {
            Some(f) => f(pid, sig),
            None => default_signal_pid(pid, sig),
        }
    };
    let sleep = |ms: i64| match &opts.sleep_fn {
        Some(f) => f(ms),
        None => default_sleep(ms),
    };
    let owner = flock_owner_signalable(root, role, &proc_root);
    if let Some(pid) = owner {
        signal(pid, "SIGTERM");
    }
    let poll_ms: i64 = 20;
    let term_wait = if opts.term_wait_ms > 0 { opts.term_wait_ms } else { 7_000 };
    let mut waited: i64 = 0;
    loop {
        if let Some(guard) = try_acquire_rotate_flock(root, role)? {
            return Ok(Some(guard));
        }
        if waited >= term_wait {
            break;
        }
        sleep(poll_ms);
        waited += poll_ms;
    }
    if let Some(pid) = owner
        && flock_owner_signalable(root, role, &proc_root) == Some(pid)
    {
        signal(pid, "SIGKILL");
    }
    let kill_wait = if opts.kill_wait_ms > 0 { opts.kill_wait_ms } else { 5_000 };
    let mut waited: i64 = 0;
    loop {
        if let Some(guard) = try_acquire_rotate_flock(root, role)? {
            return Ok(Some(guard));
        }
        if waited >= kill_wait {
            break;
        }
        sleep(poll_ms);
        waited += poll_ms;
    }
    Ok(None)
}

/// Inherited flock fd number from [`ROTATE_LOCK_FD_ENV`], when the
/// detached worker was spawned with a handed-off lock fd.
pub fn inherited_lock_fd_from_env() -> Option<i32> {
    std::env::var(ROTATE_LOCK_FD_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|fd| *fd > 2)
}

/// Record worker adoption in the rotate lock (C1490 §I.5
/// handshake, C1501 §I.1 nonce binding): stamps `workerAdoptedAt`
/// plus `workerAdoptedNonce` (this worker's own one-time nonce,
/// verified against the lock credential before dispatch) and this
/// process's pid/startTime, so the launcher's adoption wait can
/// confirm the independent worker really took over — for *this*
/// launch, never a previous launch's residual marker — before
/// reporting success.
pub fn mark_worker_adopted(
    root: &Path,
    role: &str,
    worker_nonce: &str,
    now_ms: i64,
) -> Result<Value, codinghub_rpc_types::CoreRpcError> {
    let mut patch = Map::new();
    patch.insert("workerAdoptedAt".to_string(), Value::from(now_ms));
    let nonce = worker_nonce.trim();
    if !nonce.is_empty() {
        patch.insert(
            "workerAdoptedNonce".to_string(),
            Value::String(nonce.to_string()),
        );
    }
    patch.insert(
        "pid".to_string(),
        Value::from(std::process::id() as i64),
    );
    if let Some(st) = current_self_start_time(&PathBuf::from("/proc")) {
        patch.insert("startTime".to_string(), Value::String(st));
    }
    write_rotate_lock(root, role, &Value::Object(patch))
}

/// Wait until the detached worker reports adoption via
/// `workerAdoptedAt` in the lock (C1490 §I.5), at most
/// `timeout_ms`. C1501 §I.1: when `expected_nonce` is present the
/// adoption only counts when `workerAdoptedNonce` strictly equals
/// this launch's nonce — a previous launch's residual
/// `workerAdoptedAt` (the credential write clears both markers,
/// but a slow stale worker could still re-stamp) never satisfies
/// the wait. A child that exits first, or a timeout, is an
/// honest `Err` — the launcher must then terminate the unadopted
/// child (see [`terminate_unadopted_worker`]) and clear the lock
/// instead of claiming `started`. `timeout_ms <= 0` or an
/// unverifiable `child_pid <= 0` (legacy unit spawner) skips the
/// wait.
pub fn await_worker_adoption(
    root: &Path,
    role: &str,
    child_pid: i64,
    timeout_ms: i64,
    expected_nonce: Option<&str>,
    pid_alive: &dyn Fn(i64) -> bool,
) -> Result<(), String> {
    if timeout_ms <= 0 || child_pid <= 0 {
        return Ok(());
    }
    let expected = expected_nonce
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64);
    loop {
        if let Some(lock) = read_rotate_lock(root, role) {
            let adopted = lock
                .get("workerAdoptedAt")
                .and_then(Value::as_i64)
                .is_some_and(|v| v > 0);
            let nonce_ok = match expected {
                Some(want) => lock
                    .get("workerAdoptedNonce")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    == Some(want),
                None => true,
            };
            if adopted && nonce_ok {
                return Ok(());
            }
        }
        if !pid_alive(child_pid) {
            return Err(format!(
                "worker pid={child_pid} exited before adoption (无本次 workerAdoptedNonce)"
            ));
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "worker pid={child_pid} adoption timeout after {timeout_ms}ms (无本次 workerAdoptedNonce)"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Grace (C1501 §I.3) given to an unadopted worker after
/// `SIGTERM` before escalating to `SIGKILL`.
pub const UNADOPTED_WORKER_TERM_GRACE_MS: u64 = 2_000;

/// Confirm `child_pid` exits within `budget_ms`, polling
/// `pid_alive` every 10 ms. Returns whether the process is gone.
fn wait_pid_exit(child_pid: i64, pid_alive: &dyn Fn(i64) -> bool, budget_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(budget_ms);
    loop {
        if !pid_alive(child_pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return !pid_alive(child_pid);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Terminate a detached worker that never reported adoption
/// (C1501 §I.3, shared by `cmd_exec`, `cmd_force` and the
/// watchdog hard cut): `SIGTERM` first, poll up to
/// [`UNADOPTED_WORKER_TERM_GRACE_MS`] for exit, then `SIGKILL`
/// and confirm the exit before returning. Callers clear the
/// lock only after this returns, so a slow-starting process can
/// never keep operating after its lock was cleared. Returns
/// whether the child is confirmed gone (`child_pid <= 0` is a
/// no-op `true`).
pub fn terminate_unadopted_worker(child_pid: i64, pid_alive: &dyn Fn(i64) -> bool) -> bool {
    terminate_unadopted_worker_with_signal(child_pid, pid_alive, &|pid, sig| {
        default_signal_pid(pid, sig)
    })
}

/// [`terminate_unadopted_worker`] with an injectable signal
/// sender (tests record the TERM→KILL escalation sequence).
pub fn terminate_unadopted_worker_with_signal(
    child_pid: i64,
    pid_alive: &dyn Fn(i64) -> bool,
    signal_pid: &dyn Fn(i64, &str) -> bool,
) -> bool {
    if child_pid <= 0 {
        return true;
    }
    signal_pid(child_pid, "SIGTERM");
    if wait_pid_exit(child_pid, pid_alive, UNADOPTED_WORKER_TERM_GRACE_MS) {
        return true;
    }
    signal_pid(child_pid, "SIGKILL");
    wait_pid_exit(child_pid, pid_alive, UNADOPTED_WORKER_TERM_GRACE_MS)
}

/// Options for [`terminate_rotate_lock_owner`] (JS opts subset).
#[derive(Clone, Default)]
pub struct TerminateOpts {
    /// Proc root (default `/proc`).
    pub proc_root: Option<PathBuf>,
    /// Signal sender override.
    pub signal_pid: Option<SignalPidFn>,
    /// Sleep override.
    pub sleep_fn: Option<SleepFn>,
    /// Pid-liveness override.
    pub is_alive: Option<IsPidAliveFn>,
    /// TERM->KILL escalation timeout ms (default 0 = TERM only).
    pub kill_timeout_ms: i64,
    /// Escalation poll interval ms (default 20).
    pub kill_poll_ms: i64,
}

/// Termination outcome (JS `{killed, reason, escalated?}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminateOutcome {
    /// Whether a signal was (successfully) sent.
    pub killed: bool,
    /// Machine reason.
    pub reason: String,
    /// Whether SIGKILL escalation was reached.
    pub escalated: Option<bool>,
}

/// JS `terminateRotateLockOwner(lock, opts)` (rotate.mjs:394).
pub fn terminate_rotate_lock_owner(lock: &Value, opts: &TerminateOpts) -> TerminateOutcome {
    let proc_root = opts
        .proc_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let signal = |pid: i64, sig: &str| -> bool {
        match &opts.signal_pid {
            Some(f) => f(pid, sig),
            None => default_signal_pid(pid, sig),
        }
    };
    let alive = |pid: i64| -> bool {
        match &opts.is_alive {
            Some(f) => f(pid, &proc_root),
            None => crate::revive::is_pid_alive(pid, &proc_root),
        }
    };
    let sleep = |ms: i64| match &opts.sleep_fn {
        Some(f) => f(ms),
        None => default_sleep(ms),
    };
    let pid = lock
        .get("pid")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if pid <= 0 || pid == std::process::id() as i64 {
        return TerminateOutcome {
            killed: false,
            reason: "no_foreign_pid".to_string(),
            escalated: None,
        };
    }
    if !alive(pid) {
        return TerminateOutcome {
            killed: false,
            reason: "dead".to_string(),
            escalated: None,
        };
    }
    if !is_rotate_lock_pid_match_at(pid, &proc_root, lock_start_time(lock).as_deref()) {
        return TerminateOutcome {
            killed: false,
            reason: "pid_mismatch".to_string(),
            escalated: None,
        };
    }
    let sent = signal(pid, "SIGTERM");
    if sent {
        // JS: HC_BIN/test mode settles 20ms, production 300ms.
        let wait_ms = if std::env::var_os("HC_BIN").is_some()
            || codinghub_project::test_guard::is_test_mode(None)
        {
            20
        } else {
            300
        };
        sleep(wait_ms);
    }
    if !sent {
        return TerminateOutcome {
            killed: false,
            reason: "signal_failed".to_string(),
            escalated: None,
        };
    }
    let timeout = opts.kill_timeout_ms;
    if timeout <= 0 {
        return TerminateOutcome {
            killed: true,
            reason: "sigterm_sent".to_string(),
            escalated: Some(false),
        };
    }
    let mut is_alive_now = alive(pid);
    if !is_alive_now {
        return TerminateOutcome {
            killed: true,
            reason: "sigterm_terminated".to_string(),
            escalated: Some(false),
        };
    }
    let poll = if opts.kill_poll_ms > 0 {
        opts.kill_poll_ms
    } else {
        20
    };
    let max_polls = ((timeout as f64) / (poll as f64)).ceil().max(1.0) as i64;
    let mut i = 0;
    while i < max_polls && is_alive_now {
        sleep(poll);
        is_alive_now = alive(pid);
        i += 1;
    }
    if !is_alive_now {
        return TerminateOutcome {
            killed: true,
            reason: "sigterm_terminated".to_string(),
            escalated: Some(false),
        };
    }
    if !is_rotate_lock_pid_match_at(pid, &proc_root, lock_start_time(lock).as_deref()) {
        return TerminateOutcome {
            killed: false,
            reason: "pid_mismatch_after_term".to_string(),
            escalated: Some(false),
        };
    }
    let killed = signal(pid, "SIGKILL");
    TerminateOutcome {
        killed,
        reason: if killed {
            "sigkill_sent".to_string()
        } else {
            "sigkill_failed".to_string()
        },
        escalated: Some(true),
    }
}

// ---------------------------------------------------------------------------
// Lifecycle label (rotate.mjs:891)
// ---------------------------------------------------------------------------

/// JS `setHcLifecycle(term, value, hcFn)` (rotate.mjs:891): set or
/// clear (`value=None/""`) the `codinghub.lifecycle` label.
pub fn set_hc_lifecycle(term: &str, value: Option<&str>, hc: Option<&HcFn>) -> HcResult {
    let assignment = match value.filter(|v| !v.is_empty()) {
        Some(v) => format!("{LIFECYCLE_LABEL}={v}"),
        None => format!("{LIFECYCLE_LABEL}="),
    };
    let args = vec![
        "label".to_string(),
        term.to_string(),
        assignment,
    ];
    match hc {
        Some(f) => f(&args, 15_000),
        None => HcResult::fail("hc_not_configured"),
    }
}

/// [`set_hc_lifecycle`] through a [`RotateDeps`] hc runner.
pub fn set_hc_lifecycle_deps(deps: &RotateDeps, term: &str, value: Option<&str>) -> HcResult {
    set_hc_lifecycle(term, value, deps.hc.as_ref())
}

// ---------------------------------------------------------------------------
// Rotating-state determination (rotate.mjs:1084)
// ---------------------------------------------------------------------------

/// Options for [`is_role_rotating`].
#[derive(Clone, Default)]
pub struct IsRoleRotatingOpts {
    /// Clock override (ms).
    pub now_ms: Option<i64>,
    /// Proc root override.
    pub proc_root: Option<PathBuf>,
    /// Settings override (default: global rotate settings).
    pub settings: Option<codinghub_rpc_types::RotateSettings>,
    /// Pid-liveness override.
    pub is_pid_alive: Option<IsPidAliveFn>,
    /// Lock reader override.
    pub lock_reader: Option<LockReaderFn>,
}

/// JS `isRoleRotating(root, role, termLabels, opts)` (rotate.mjs:1084):
/// returns `rotating` / `rotating_blocked` / `None`.
pub fn is_role_rotating(
    root: &Path,
    role: &str,
    term_labels: &BTreeMap<String, String>,
    opts: &IsRoleRotatingOpts,
    deps: &RotateDeps,
) -> Option<&'static str> {
    let life = term_labels.get(LIFECYCLE_LABEL).map(String::as_str);
    if life == Some("rotating_blocked") {
        return Some("rotating_blocked");
    }
    if life != Some("rotating") {
        return None;
    }
    let lock = match &opts.lock_reader {
        Some(f) => f(root, role),
        None => read_rotate_lock(root, role),
    };
    let Some(lock) = lock else {
        return Some("rotating");
    };
    if lock.get("blocked") == Some(&Value::Bool(true)) {
        return Some("rotating_blocked");
    }
    // Legacy portal state: a lock left at phase `rotate_failed`
    // (server.mjs collectActiveRotates parity) is blocked, never a
    // healthy `rotating`.
    if lock.get("phase").and_then(Value::as_str) == Some("rotate_failed") {
        return Some("rotating_blocked");
    }
    let phase = lock.get("phase").and_then(Value::as_str).unwrap_or("");
    if is_switch_deadlock_phase(phase) {
        let settings = match &opts.settings {
            Some(s) => s.clone(),
            None => {
                let path = crate::rotate_config::get_rotate_settings_path_with_env(Some(&deps.env));
                crate::rotate_config::read_rotate_settings(&path)
            }
        };
        let now = opts.now_ms.unwrap_or_else(|| deps.now_ms());
        let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
        let proc_root = opts
            .proc_root
            .clone()
            .unwrap_or_else(|| deps.proc_root_path());
        let alive = match &opts.is_pid_alive {
            Some(f) => f(pid, &proc_root),
            None => deps.pid_alive(pid, &proc_root),
        };
        // C1448 §1: a starttime mismatch proves the pid was reused
        // by an unrelated process — the lock owner is not alive.
        let alive = alive && lock_pid_start_matches(&lock, &proc_root);
        let started = lock
            .get("phaseStartedAt")
            .and_then(Value::as_i64)
            .or_else(|| lock.get("startedAt").and_then(Value::as_i64))
            .unwrap_or(0);
        if started != 0
            && now - started >= settings.switch_deadlock_min * 60_000
            && !alive
        {
            return Some("rotating_blocked");
        }
    }
    Some("rotating")
}

// ---------------------------------------------------------------------------
// Old-session error state (rotate.mjs:308)
// ---------------------------------------------------------------------------

/// JS `isOldSessionErrorState(g)` (rotate.mjs:308).
pub fn is_old_session_error_state(g: &RotateTermObs) -> bool {
    match &g.status {
        Some(Value::String(s)) => s == "error",
        Some(Value::Object(map)) => map.get("state").and_then(Value::as_str) == Some("error"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Mail queue subset (mail.mjs primitives rotate.mjs consumes)
// ---------------------------------------------------------------------------

/// Mailbox directory view (`work/mail/<role>/...`, sanitized role).
pub fn mail_dir(root: &Path, role: &str) -> PathBuf {
    root.join("work").join("mail").join(sanitize_role(role))
}

/// JS `sanitizeRole` (mail.mjs): non-token chars -> `_`, strip leading
/// `_`, cap 64, fallback `unknown`.
pub fn sanitize_role(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('_');
    let capped: String = trimmed.chars().take(64).collect();
    if capped.is_empty() {
        "unknown".to_string()
    } else {
        capped
    }
}

// C1448 §2: mail-queue primitives delegate to the settled
// `codinghub-mail` bottom layer (`codinghub_mail::mail`). These
// wrappers only adapt signatures and lifecycle role sanitization;
// queue reads, transitions, enqueue, mail-log appends, stash
// creation and legacy-inbox migration no longer live here.
// `codinghub_mail::flow` / `steps::dispatch` are intentionally NOT
// used (C1456 boundary): courier kicks go through the mandatory
// `MailSender` gateway at the call sites that need them.

fn mail_role(role: &str) -> String {
    sanitize_role(role)
}

/// JS `listQueue(root, role)` (mail.mjs:449): queue letters in FIFO
/// (filename) order, corrupt files skipped.
pub fn list_queue(root: &Path, role: &str) -> Vec<Value> {
    codinghub_mail::mail::list_queue(root, &mail_role(role))
}

/// JS mail id validity (`MAIL_ID_RE` = `^\d{13}-\d{6}-[A-Za-z0-9_-]+$`).
pub fn is_mail_id(value: &str) -> bool {
    codinghub_mail::mail::is_valid_mail_id(value)
}

/// JS `readMail(root, role, id)` (mail.mjs:437).
pub fn read_mail_record(root: &Path, role: &str, id: &str) -> Option<Value> {
    codinghub_mail::mail::read_mail(root, &mail_role(role), id)
}

/// Checked form of [`transition_mail`]: a patch write failure is
/// returned as `Err(..)` instead of being flattened into `None`
/// ("no such letter"), so callers that must not report success on a
/// failed patch (C1475 §3.3) can tell a lost write apart from a
/// genuinely missing/refused letter (`Ok(None)`).
pub fn transition_mail_checked(
    root: &Path,
    role: &str,
    id: &str,
    patch: &Value,
    to_dir: Option<&str>,
) -> Result<Option<Value>, String> {
    let patch_map = patch.as_object().cloned().unwrap_or_default();
    codinghub_mail::mail::transition_mail(root, &mail_role(role), id, patch_map, to_dir)
        .map_err(|e| e.message)
}

/// JS `transitionMail(root, role, id, patch, toDir)` (mail.mjs:483),
/// including the C109 terminal-state guard inside `codinghub-mail`.
/// Returns the merged record, or `None` when not found / refused.
///
/// Compatibility wrapper retained with its original signature: it
/// still flattens write errors to `None`. Lifecycle-internal paths
/// that patch letters on a success-critical route use
/// [`transition_mail_checked`] and propagate the error instead.
pub fn transition_mail(
    root: &Path,
    role: &str,
    id: &str,
    patch: &Value,
    to_dir: Option<&str>,
) -> Option<Value> {
    transition_mail_checked(root, role, id, patch, to_dir).unwrap_or_default()
}

/// Enqueue request for [`enqueue_mail_record`].
#[derive(Debug, Clone, Default)]
pub struct EnqueueMailReq {
    /// Sender.
    pub from: String,
    /// Recipient.
    pub to: String,
    /// Type tag.
    pub mail_type: Option<String>,
    /// System flag.
    pub system: bool,
    /// Signed body.
    pub signed: String,
    /// Timestamp ms (0 = now).
    pub now_ms: i64,
    /// Target terminal.
    pub target_term: Option<String>,
    /// Target engine.
    pub target_engine: Option<String>,
    /// Session-scoped flag.
    pub session_scoped: bool,
    /// Bound native id.
    pub bound_native_id: Option<String>,
    /// Urgent flag.
    pub urgent: bool,
    /// Fresh pre-captured id.
    pub fresh_pre_captured_id: Option<String>,
    /// System code.
    pub system_code: Option<String>,
}

/// JS `enqueueMail` subset used by rotate delivery paths
/// (mail.mjs:272), delegated to `codinghub_mail::mail::enqueue_mail`.
/// Returns `(id, deduped)`.
pub fn enqueue_mail_record(root: &Path, req: &EnqueueMailReq) -> Result<(String, bool), String> {
    let mail_req = codinghub_mail::mail::EnqueueMailRequest {
        from: req.from.clone(),
        to: mail_role(&req.to),
        msg_type: req.mail_type.clone(),
        system: req.system,
        signed: req.signed.clone(),
        now: (req.now_ms != 0).then_some(req.now_ms),
        ttl_ms: None,
        target_term: req.target_term.clone(),
        target_engine: req.target_engine.clone(),
        session_scoped: req.session_scoped,
        bound_native_id: req.bound_native_id.clone(),
        urgent: req.urgent,
        fresh_pre_captured_id: req.fresh_pre_captured_id.clone(),
        origin: None,
        summary: None,
        body: None,
        created_at: None,
        idempotency_key: None,
        system_code: if req.system {
            req.system_code.clone()
        } else {
            None
        },
    };
    codinghub_mail::mail::enqueue_mail(root, &mail_req)
        .map(|r| (r.id, r.deduped))
        .map_err(|e| e.message)
}

/// JS `normalizeNativeId` (mail.mjs:66).
pub fn normalize_native_id(raw: Option<&str>) -> Option<String> {
    let s = raw.unwrap_or("").trim();
    if s.is_empty() || s == "—" {
        None
    } else {
        Some(s.to_string())
    }
}

/// Append one TSV mail-log line through
/// `codinghub_mail::mail::append_mail_log` (volume + lock + index
/// state machine lives in `codinghub-mail`). Returns the seq
/// written, or 0 on failure.
#[allow(clippy::too_many_arguments)]
pub fn append_mail_log(
    root: &Path,
    role: &str,
    event: &str,
    from: &str,
    to: &str,
    id: &str,
    reason: &str,
    extra: Option<&str>,
) -> i64 {
    let fields = codinghub_mail::mail::LogFields {
        from,
        to,
        id,
        reason,
        extra: extra.unwrap_or(""),
        now: None,
    };
    match codinghub_mail::mail::append_mail_log(root, &mail_role(role), event, fields, None) {
        Ok((seq, _, _)) => seq as i64,
        Err(_) => 0,
    }
}

/// JS `kickMail(root, role)` (mail.mjs:1364): write `.kick` timestamp.
pub fn kick_mail_file(root: &Path, role: &str) -> bool {
    codinghub_mail::mail::kick_mail(root, &mail_role(role)).is_ok()
}

/// Legacy-handoff migration outcome (JS `{letters, stashes, skipped}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MigrateOutcome {
    /// Migrated inbox letters.
    pub letters: i64,
    /// Migrated stashes.
    pub stashes: i64,
    /// Skipped (corrupt) letters retained in place.
    pub skipped: i64,
}

/// Create a mail stash through
/// `codinghub_mail::mail::create_stash` (`.md` body + `.json`
/// metadata), returns the stash id (empty on failure).
pub fn create_mail_stash(
    root: &Path,
    role: &str,
    term: &str,
    text: &str,
    state: &str,
) -> String {
    codinghub_mail::mail::create_stash(
        root,
        &mail_role(role),
        Some(term),
        text,
        state,
        None,
        None,
        None,
        None,
    )
    .unwrap_or_default()
}

/// JS `migrateLegacyHandoffs(root, role)` (mail.mjs:1323), delegated
/// to `codinghub_mail::mail::migrate_legacy_handoffs`.
pub fn migrate_legacy_handoffs(root: &Path, role: &str) -> MigrateOutcome {
    match codinghub_mail::mail::migrate_legacy_handoffs(root, &mail_role(role)) {
        Ok(r) => MigrateOutcome {
            letters: r.letters as i64,
            stashes: r.stashes as i64,
            skipped: r.skipped as i64,
        },
        Err(_) => MigrateOutcome::default(),
    }
}

/// Reset-notifications outcome (JS `{cancelled, reset}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResetNotificationsOutcome {
    /// Cancelled (dead) letter ids.
    pub cancelled: Vec<String>,
    /// Reset letter ids.
    pub reset: Vec<String>,
}

// C1448 §2: session-change notification reset and overlimit-hold
// release delegate to `codinghub_mail::mail` (same settled bottom
// layer); only the outcome-shape adaptation lives here.

/// JS `resetSeatNotificationsOnSessionChange` (mail.mjs:977),
/// delegated to `codinghub_mail::mail`.
pub fn reset_seat_notifications_on_session_change(
    root: &Path,
    role: &str,
    old_native_id: Option<&str>,
    new_native_id: Option<&str>,
    before_ms: i64,
) -> ResetNotificationsOutcome {
    let (cancelled, reset) = codinghub_mail::mail::reset_seat_notifications_on_session_change(
        root,
        &mail_role(role),
        old_native_id,
        new_native_id,
        (before_ms > 0).then_some(before_ms),
        true,
        "superseded_by_rotate",
    );
    ResetNotificationsOutcome { cancelled, reset }
}

/// Revive respawn variant (JS `resetSeatNotificationsAfterRespawn`):
/// same native session continues, so session-scoped letters are
/// kept (`cancelSessionScoped: false`).
pub fn reset_seat_notifications_on_respawn(
    root: &Path,
    role: &str,
    before_ms: i64,
) -> ResetNotificationsOutcome {
    let (cancelled, reset) = codinghub_mail::mail::reset_seat_notifications_on_session_change(
        root,
        &mail_role(role),
        None,
        None,
        (before_ms > 0).then_some(before_ms),
        false,
        "superseded_by_rotate",
    );
    ResetNotificationsOutcome { cancelled, reset }
}

/// Release overlimit hold outcome (JS `{cleared, released}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReleaseHoldOutcome {
    /// Whether the overlimit seat state was cleared.
    pub cleared: bool,
    /// Released queued letters.
    pub released: i64,
}

/// JS `releaseRotateOverlimitHold` (mail.mjs:1539), delegated to
/// `codinghub_mail::mail::release_rotate_overlimit_hold`.
pub fn release_rotate_overlimit_hold(root: &Path, role: &str) -> ReleaseHoldOutcome {
    match codinghub_mail::mail::release_rotate_overlimit_hold(root, &mail_role(role), true) {
        Ok((cleared, released)) => ReleaseHoldOutcome {
            cleared,
            released: released as i64,
        },
        Err(_) => ReleaseHoldOutcome::default(),
    }
}

// ---------------------------------------------------------------------------
// Surgery terminal double-lock guard (C1460 §2)
// ---------------------------------------------------------------------------

/// `HcRunner` adapter over [`RotateDeps::hc_call`] for
/// `codinghub_mail::pty_lock`.
struct DepsHcRunner<'a> {
    deps: &'a RotateDeps,
}

impl codinghub_mail::pty_lock::HcRunner for DepsHcRunner<'_> {
    fn hc(
        &self,
        args: &[String],
        timeout_ms: u64,
    ) -> codinghub_mail::hc::HcResult {
        let r = self.deps.hc_call(args, timeout_ms as i64);
        codinghub_mail::hc::HcResult {
            status: r.status as i32,
            out: r.out,
            err: r.err,
            error: r.error,
        }
    }
}

static TYPING_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, &'static std::sync::Mutex<()>>>,
> = std::sync::OnceLock::new();

fn typing_lock_for(term: &str) -> &'static std::sync::Mutex<()> {
    let registry = TYPING_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    let map: &mut HashMap<String, &'static std::sync::Mutex<()>> = &mut guard;
    if let Some(existing) = map.get(term).copied() {
        return existing;
    }
    let leaked: &'static std::sync::Mutex<()> = Box::leak(Box::new(std::sync::Mutex::new(())));
    map.insert(term.to_string(), leaked);
    leaked
}

/// Shared ownership record for a [`SurgeryTerminalGuard`]'s PTY-lock
/// labels (C1475 §2.3): the background renewer and the drop path both
/// verify the pane labels still carry exactly this reason/message/
/// timestamp before touching them, so a lock since taken over by
/// someone else is never renewed or cleared by us.
#[derive(Debug, Clone)]
struct SurgeryPtyOwner {
    reason: String,
    message: String,
    locked_at: i64,
}

/// Default surgery PTY-lock renew interval (ms): comfortably below
/// the 10-minute label TTL so a long surgery never lets its lock
/// expire mid-flight. `ROTATE_PTY_LOCK_RENEW_MS=0` disables the
/// renewer; tests use a small positive value to observe renewal.
const SURGERY_PTY_RENEW_DEFAULT_MS: i64 = 120_000;

fn surgery_pty_renew_interval_ms(deps: &RotateDeps) -> i64 {
    match deps.env.get("ROTATE_PTY_LOCK_RENEW_MS") {
        Some(raw) => raw
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v >= 0)
            .unwrap_or(SURGERY_PTY_RENEW_DEFAULT_MS),
        None => SURGERY_PTY_RENEW_DEFAULT_MS,
    }
}

/// Whether the pane labels currently prove somebody else owns the
/// PTY lock. Unreadable/empty labels prove nothing (legacy test
/// doubles and error observations); a present-but-different
/// reason/message/timestamp is conclusive foreign ownership.
fn surgery_pty_foreign_owned(
    deps: &RotateDeps,
    term: &str,
    owner: &SurgeryPtyOwner,
) -> bool {
    let obs = deps.hc_get_obs(term);
    let labels = &obs.labels;
    let Some(reason) = labels
        .get(codinghub_mail::pty_lock::PTY_LOCK_LABEL)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let message = labels
        .get(codinghub_mail::pty_lock::PTY_LOCK_MSG_LABEL)
        .map(|s| s.trim())
        .unwrap_or("");
    let at = labels
        .get(codinghub_mail::pty_lock::PTY_LOCK_AT_LABEL)
        .and_then(|s| s.trim().parse::<i64>().ok());
    reason != owner.reason.as_str()
        || message != owner.message.as_str()
        || at != Some(owner.locked_at)
}

/// RAII double lock for surgery terminal operations (C1460 §2):
/// stopping the old session, launching the new one and sending
/// `/new` all happen while this guard is held — the in-process
/// per-terminal typing lock plus the `codinghub_mail::pty_lock`
/// delivery-lock labels on the pane. Drop (including panic unwind)
/// releases both.
///
/// C1475 §2.3: a background thread renews the PTY-lock labels well
/// inside their 10-minute TTL for the guard's whole lifetime, and
/// the drop path re-verifies label ownership before clearing — it
/// never tears down a lock that now belongs to someone else.
pub struct SurgeryTerminalGuard {
    term: String,
    deps: RotateDeps,
    _typing: Option<std::sync::MutexGuard<'static, ()>>,
    owner: std::sync::Arc<std::sync::Mutex<SurgeryPtyOwner>>,
    renew_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    renew_thread: Option<std::thread::JoinHandle<()>>,
    released: bool,
}

impl SurgeryTerminalGuard {
    /// Acquire both locks for `term`. `None` when the delivery-lock
    /// label write fails (the typing lock is released again).
    pub fn acquire(deps: &RotateDeps, term: &str, role: &str) -> Option<Self> {
        let typing_lock = typing_lock_for(term);
        let typing: std::sync::MutexGuard<'static, ()> = typing_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runner = DepsHcRunner { deps };
        let message = format!("rotate surgery {role}");
        let res = codinghub_mail::pty_lock::acquire_pty_lock(
            &runner,
            term,
            "rotate-surgery",
            &message,
            Some(codinghub_mail::pty_lock::PTY_LOCK_DEFAULT_TTL_MS as u64),
            deps.now_ms(),
        );
        if !res.ok {
            return None;
        }
        let owner = std::sync::Arc::new(std::sync::Mutex::new(SurgeryPtyOwner {
            reason: res.reason.clone(),
            message: res.message.clone(),
            locked_at: res.locked_at,
        }));
        let renew_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let interval_ms = surgery_pty_renew_interval_ms(deps);
        let renew_thread = if interval_ms > 0 {
            let deps_c = deps.clone();
            let term_c = term.to_string();
            let owner_c = std::sync::Arc::clone(&owner);
            let stop_c = std::sync::Arc::clone(&renew_stop);
            Some(std::thread::spawn(move || {
                loop {
                    // Sleep the interval in short slices so Drop can
                    // join promptly instead of waiting out the TTL.
                    let mut slept_ms: i64 = 0;
                    while slept_ms < interval_ms {
                        if stop_c.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        let slice = (interval_ms - slept_ms).min(10);
                        std::thread::sleep(std::time::Duration::from_millis(slice as u64));
                        slept_ms += slice;
                    }
                    if stop_c.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let snapshot = owner_c
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if surgery_pty_foreign_owned(&deps_c, &term_c, &snapshot) {
                        // Lock was taken over: stop renewing, never
                        // steal it back.
                        return;
                    }
                    let runner = DepsHcRunner { deps: &deps_c };
                    let renewed = codinghub_mail::pty_lock::acquire_pty_lock(
                        &runner,
                        &term_c,
                        &snapshot.reason,
                        &snapshot.message,
                        Some(
                            codinghub_mail::pty_lock::PTY_LOCK_DEFAULT_TTL_MS as u64,
                        ),
                        deps_c.now_ms(),
                    );
                    if renewed.ok {
                        let mut guard = owner_c
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.locked_at = renewed.locked_at;
                    }
                }
            }))
        } else {
            None
        };
        Some(Self {
            term: term.to_string(),
            deps: deps.clone(),
            _typing: Some(typing),
            owner,
            renew_stop,
            renew_thread,
            released: false,
        })
    }

    /// Explicitly release surgery PTY + typing locks (C1694). Idempotent so
    /// `Drop` is a no-op afterward and never clears a later foreign lock.
    pub fn release(&mut self) {
        if self.released { return; }
        self.released = true;
        self.renew_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.renew_thread.take() { let _ = handle.join(); }
        let owner = self.owner.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if !surgery_pty_foreign_owned(&self.deps, &self.term, &owner) {
            let (runner, term) = (DepsHcRunner { deps: &self.deps }, self.term.clone());
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = codinghub_mail::pty_lock::release_pty_lock(&runner, &term);
            }));
        }
        let _ = self._typing.take();
    }
}

impl Drop for SurgeryTerminalGuard { fn drop(&mut self) { self.release(); } }

// ---------------------------------------------------------------------------
// Internal mail HTTP delivery (rotate.mjs:456-620)
// ---------------------------------------------------------------------------

/// JS `resolveMailInternalUrl(env)` (rotate.mjs:456).
pub fn resolve_mail_internal_url(env: &HashMap<String, String>) -> String {
    let explicit = env
        .get("CODINGHUB_MAIL_INTERNAL_URL")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !explicit.is_empty() {
        return explicit;
    }
    let port_raw = env
        .get("INITIALIZER_PORT")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env.get("PORTAL_PORT").filter(|s| !s.trim().is_empty()))
        .cloned()
        .unwrap_or_else(|| "7320".to_string());
    let port = port_raw.trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v as i64).unwrap_or(7320);
    format!("http://127.0.0.1:{port}")
}

/// JS `mailInternalClientTimeoutMs(awaitMs)` (rotate.mjs:463):
/// `min(90000, max(15000, awaitMs + 15000))`, non-number -> base 0.
pub fn mail_internal_client_timeout_ms(await_ms: f64) -> i64 {
    let n = if await_ms.is_finite() { await_ms } else { 0.0 };
    let v = (n + 15_000.0) as i64;
    v.clamp(15_000, 90_000)
}

/// Real one-shot HTTP POST to the local mail-internal endpoint
/// (JS `postInternalMailSystemNow`, rotate.mjs:469) over
/// `TcpStream`: reports whether the connection was established and
/// the HTTP result; never delivers locally as a side effect.
pub fn post_internal_mail_system_now_real(
    body: &Value,
    timeout_ms: i64,
    env: &HashMap<String, String>,
) -> PostInternalOutcome {
    let url = resolve_mail_internal_url(env);
    let Some(rest) = url.strip_prefix("http://") else {
        return PostInternalOutcome {
            connected: false,
            error: Some("bad_url".to_string()),
            ..Default::default()
        };
    };
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p.parse::<u16>().unwrap_or(80);
            (h.to_string(), port)
        }
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return PostInternalOutcome {
            connected: false,
            error: Some("bad_url".to_string()),
            ..Default::default()
        };
    }
    let payload = serde_json::to_string(body).unwrap_or_default();
    let path_prefix = base_path.trim_end_matches('/');
    let path = format!("{path_prefix}/_internal/mail/system-now");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let addr = format!("{host}:{port}");
    let timeout = std::time::Duration::from_millis(timeout_ms.max(1) as u64);
    let socket_addrs: Vec<std::net::SocketAddr> = match std::net::ToSocketAddrs::to_socket_addrs(&addr.as_str()) {
        Ok(iter) => iter.collect(),
        Err(e) => {
            return PostInternalOutcome {
                connected: false,
                error: Some(io_error_code(&e)),
                ..Default::default()
            };
        }
    };
    let Some(socket_addr) = socket_addrs.first().copied() else {
        return PostInternalOutcome {
            connected: false,
            error: Some("bad_url".to_string()),
            ..Default::default()
        };
    };
    let mut stream = match std::net::TcpStream::connect_timeout(&socket_addr, timeout) {
        Ok(s) => s,
        Err(e) => {
            return PostInternalOutcome {
                connected: false,
                error: Some(io_error_code(&e)),
                ..Default::default()
            };
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if stream.write_all(request.as_bytes()).is_err() {
        return PostInternalOutcome {
            connected: true,
            error: Some("write_failed".to_string()),
            ..Default::default()
        };
    }
    let mut raw = String::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() < 64 * 1024 {
                    raw.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                if raw.contains("\r\n\r\n") {
                    // Best effort: stop once headers arrived and the
                    // declared body is (probably) complete; the
                    // `Connection: close` server closes anyway.
                    if let Some(idx) = raw.find("\r\n\r\n") {
                        let body_part = &raw[idx + 4..];
                        if let Some(cl) = raw[..idx]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        {
                            if body_part.len() >= cl {
                                break;
                            }
                        } else if !body_part.is_empty() {
                            // No length header: one more read attempt
                            // would block until timeout; accept the
                            // chunked/first packet as the full body
                            // only when the stream already buffered
                            // parseable JSON. Fall through to keep
                            // reading until close/timeout otherwise.
                        }
                    }
                }
            }
            Err(e) => {
                return PostInternalOutcome {
                    connected: true,
                    error: Some(io_error_code(&e)),
                    ..Default::default()
                };
            }
        }
        if raw.len() >= 64 * 1024 {
            break;
        }
    }
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<i64>().ok());
    let body_text = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    // De-chunk when needed (best effort).
    let decoded = decode_chunked_if_needed(&body_text);
    let parsed = serde_json::from_str::<Value>(&decoded).ok();
    PostInternalOutcome {
        connected: true,
        status,
        body: parsed,
        error: None,
    }
}

pub(crate) fn decode_chunked_if_needed(body: &str) -> String {
    // Very small decoder: only engages when the first line is a hex
    // chunk size. Anything else returns the input unchanged.
    let mut lines = body.lines();
    let Some(first) = lines.next() else {
        return body.to_string();
    };
    if usize::from_str_radix(first.trim(), 16).is_err() {
        return body.to_string();
    }
    let mut out = String::new();
    let mut rest = body;
    while let Some(idx) = rest.find("\r\n") {
        let Ok(size) = usize::from_str_radix(rest[..idx].trim(), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let start = idx + 2;
        let Some(chunk) = rest.get(start..start + size) else {
            break;
        };
        out.push_str(chunk);
        rest = rest.get(start + size + 2..).unwrap_or("");
        if rest.is_empty() {
            break;
        }
    }
    out
}

fn io_error_code(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED".to_string(),
        std::io::ErrorKind::TimedOut => "ETIMEDOUT".to_string(),
        _ => {
            let raw = e.raw_os_error().unwrap_or(0);
            match raw {
                111 => "ECONNREFUSED".to_string(),
                110 => "ETIMEDOUT".to_string(),
                101 => "ENETUNREACH".to_string(),
                113 => "EHOSTUNREACH".to_string(),
                _ => e.to_string(),
            }
        }
    }
}

/// JS `deliverSystemNowPreferServer(root, role, signedText, opts)`
/// (rotate.mjs:524): enqueue first (0-second persist, file subset),
/// then try the local internal HTTP endpoint; only a never-connected
/// ECONNREFUSED/EHOSTUNREACH/ENETUNREACH falls back to in-process
/// courier delivery of the same letter id. Every other HTTP result
/// returns the id plus current letter state (the resident courier
/// completes delivery later).
pub fn deliver_system_now_prefer_server(
    root: &Path,
    role: &str,
    signed_text: &str,
    opts: &DeliverCallOpts,
    deps: &RotateDeps,
) -> DeliverOutcome {
    if root.as_os_str().is_empty()
        || role.trim().is_empty()
        || signed_text.trim().is_empty()
    {
        return DeliverOutcome {
            ok: false,
            error: Some("bad_args".to_string()),
            ..Default::default()
        };
    }
    let from = if opts.from.trim().is_empty() {
        "rotate".to_string()
    } else {
        opts.from.clone()
    };
    // Term resolution fail-closed (F1): an explicitly given term
    // must resolve before anything is enqueued.
    let mut target_term: Option<String> = None;
    if let Some(term) = opts.term.as_deref().filter(|s| !s.is_empty()) {
        if deps.hc_get.is_none() {
            return DeliverOutcome {
                ok: false,
                error: Some("target_unresolved".to_string()),
                code: Some("target_unresolved".to_string()),
                ..Default::default()
            };
        }
        let g = deps.hc_get_obs(term);
        if g.error {
            return DeliverOutcome {
                ok: false,
                error: Some("target_unresolved".to_string()),
                code: Some("target_unresolved".to_string()),
                ..Default::default()
            };
        }
        target_term = Some(
            g.address
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| g.name.clone())
                .unwrap_or_else(|| term.to_string()),
        );
    }
    let target_engine = opts.engine.clone().filter(|s| !s.trim().is_empty());
    let enq_req = EnqueueMailReq {
        from: from.clone(),
        to: role.to_string(),
        mail_type: opts.mail_type.clone(),
        system: true,
        signed: signed_text.to_string(),
        now_ms: 0,
        target_term: target_term.clone(),
        target_engine: target_engine.clone(),
        session_scoped: opts.session_scoped,
        bound_native_id: opts.bound_native_id.clone(),
        urgent: opts.urgent,
        fresh_pre_captured_id: opts.fresh_pre_captured_id.clone(),
        system_code: Some(opts.mail_type.clone().unwrap_or_else(|| "rotate_instruct".to_string())),
    };
    let (id, enqueued_deduped) = match enqueue_mail_record(root, &enq_req) {
        Ok(pair) => pair,
        Err(e) => {
            return DeliverOutcome {
                ok: false,
                error: Some(e),
                ..Default::default()
            };
        }
    };
    if let Some(fresh) = &opts.fresh_pre_captured_id
        && let Some(rec) = read_mail_record(root, role, &id) {
            let current = rec
                .get("freshPreCapturedId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if current != fresh.as_str() {
                let mut patch = Map::new();
                patch.insert("freshPreCapturedId".to_string(), Value::String(fresh.clone()));
                // C1475 §3.3: a failed fresh-id patch is a real
                // delivery failure — the letter stays queued, but
                // success must not be reported over a lost write.
                match transition_mail_checked(root, role, &id, &Value::Object(patch), None) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        return DeliverOutcome {
                            ok: false,
                            id: Some(id.clone()),
                            error: Some(
                                "fresh_pre_captured_patch_refused".to_string(),
                            ),
                            state: Some("queued".to_string()),
                            ..Default::default()
                        };
                    }
                    Err(e) => {
                        return DeliverOutcome {
                            ok: false,
                            id: Some(id.clone()),
                            error: Some(e),
                            state: Some("queued".to_string()),
                            ..Default::default()
                        };
                    }
                }
            }
        }
    dispatch_system_letter_prefer_server(root, role, &id, enqueued_deduped, &from, signed_text, target_term, target_engine, opts, deps)
}

/// Re-dispatch an already-enqueued system letter `id` without re-enqueueing (C1694).
pub fn redeliver_system_letter_prefer_server(root: &Path, role: &str, id: &str, signed_text: &str, opts: &DeliverCallOpts, deps: &RotateDeps) -> DeliverOutcome {
    let from = if opts.from.trim().is_empty() { "rotate" } else { opts.from.as_str() };
    let target_engine = opts.engine.clone().filter(|s| !s.trim().is_empty());
    let target_term = read_mail_record(root, role, id)
        .and_then(|l| l.get("targetTerm").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
    dispatch_system_letter_prefer_server(root, role, id, false, from, signed_text, target_term, target_engine, opts, deps)
}

#[allow(clippy::too_many_arguments)]
fn dispatch_system_letter_prefer_server(root: &Path, role: &str, id: &str, enqueued_deduped: bool, from: &str, signed_text: &str, target_term: Option<String>, target_engine: Option<String>, opts: &DeliverCallOpts, deps: &RotateDeps) -> DeliverOutcome {
    let (id, from, env) = (id.to_string(), from.to_string(), deps.env_or(&opts.env));
    let local_deliver = |reason: Option<&str>, deps: &RotateDeps| -> DeliverOutcome {
        if let Some(reason) = reason {
            let _ = append_mail_log(root, role, "offline_fallback", &from, role, &id, reason, None);
        }
        let req = LocalDeliverReq {
            root: root.to_path_buf(),
            role: role.to_string(),
            signed_text: signed_text.to_string(),
            await_ms: opts.await_ms,
            from: from.clone(),
            mail_type: opts.mail_type.clone(),
            engine: target_engine.clone(),
            term: target_term.clone().or_else(|| opts.term.clone()),
            session_scoped: opts.session_scoped,
            bound_native_id: opts.bound_native_id.clone(),
            urgent: opts.urgent,
            fresh_pre_captured_id: opts.fresh_pre_captured_id.clone(),
            enqueued_id: id.clone(),
        };
        let mut result = match &deps.local_deliver {
            Some(f) => f(&req),
            None => {
                // The letter is already enqueued on disk by the
                // caller; the mandatory mail gateway kicks the
                // courier. A kick failure keeps the letter queued
                // (the tick/webhook retry will re-kick) — reported
                // honestly instead of a fabricated delivery.
                match deps.mail_sender.kick_mail(root, role) {
                    Ok(()) => DeliverOutcome {
                        ok: true,
                        id: Some(id.clone()),
                        deduped: enqueued_deduped,
                        ..Default::default()
                    },
                    Err(e) => DeliverOutcome {
                        ok: false,
                        id: Some(id.clone()),
                        error: Some(e.message().to_string()),
                        state: Some("queued".to_string()),
                        ..Default::default()
                    },
                }
            }
        };
        result.deduped = enqueued_deduped || result.deduped;
        if result.id.is_none() {
            result.id = Some(id.clone());
        }
        result
    };

    let explicit_url = env
        .get("CODINGHUB_MAIL_INTERNAL_URL")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let hc_bin = env.get("HC_BIN").is_some_and(|s| !s.is_empty());
    // C1460 §1: an independent worker never shortcuts to local
    // delivery — it always tries the core `mail.systemNow` first.
    if hc_bin && explicit_url.is_empty() && !opts.detached_worker {
        return local_deliver(None, deps);
    }
    let await_ms_num = if opts.await_ms != 0 { opts.await_ms } else { 60_000 };
    let mut body = Map::new();
    body.insert("root".to_string(), Value::String(root.to_string_lossy().to_string()));
    body.insert("role".to_string(), Value::String(role.to_string()));
    body.insert("id".to_string(), Value::String(id.clone()));
    body.insert("awaitMs".to_string(), Value::from(await_ms_num));
    if let Some(e) = &target_engine {
        body.insert("engine".to_string(), Value::String(e.clone()));
    }
    if let Some(t) = &target_term {
        body.insert("term".to_string(), Value::String(t.clone()));
    }
    if let Some(f) = &opts.fresh_pre_captured_id {
        body.insert("freshPreCapturedId".to_string(), Value::String(f.clone()));
    }
    let body_value = if opts.detached_worker {
        // C1460 §1: independent workers speak the frozen
        // `mail.systemNow` contract — `InternalSystemNowParams`
        // carrying only the letter id (never body text).
        let params = codinghub_rpc_types::InternalSystemNowParams {
            root: root.to_string_lossy().to_string(),
            role: role.to_string(),
            id: id.clone(),
            await_ms: Some(Some(await_ms_num)),
            engine: target_engine.clone(),
            term: target_term.clone().map(Some),
            extra: Default::default(),
        };
        serde_json::to_value(&params).unwrap_or_else(|_| Value::Object(body.clone()))
    } else {
        Value::Object(body)
    };
    let timeout_ms = mail_internal_client_timeout_ms(await_ms_num as f64);
    let post = match &deps.post_internal {
        Some(f) => f(&body_value, timeout_ms),
        None => post_internal_mail_system_now_real(&body_value, timeout_ms, &env),
    };
    if post.connected {
        let status = post.status.unwrap_or(0);
        if (200..300).contains(&status) {
            let mut out = DeliverOutcome {
                ok: true,
                id: Some(id.clone()),
                deduped: enqueued_deduped,
                status: Some(status),
                ..Default::default()
            };
            if let Some(reply) = &post.body {
                if let Some(rid) = reply.get("id").and_then(Value::as_str) {
                    out.id = Some(rid.to_string());
                }
                if reply.get("deduped") == Some(&Value::Bool(true)) {
                    out.deduped = true;
                }
                if reply.get("ok") == Some(&Value::Bool(false)) {
                    out.ok = false;
                }
                out.reason = reply.get("reason").and_then(Value::as_str).map(str::to_string);
                out.code = reply.get("code").and_then(Value::as_str).map(str::to_string);
                out.state = reply.get("state").and_then(Value::as_str).map(str::to_string);
                out.dead = reply.get("dead").cloned();
            }
            if post.body.is_none() {
                out.ok = status != 0;
            }
            return out;
        }
        let rec = read_mail_record(root, role, &id);
        return DeliverOutcome {
            ok: false,
            id: Some(id.clone()),
            deduped: enqueued_deduped,
            transport: Some("http".to_string()),
            status: post.status,
            code: post
                .body
                .as_ref()
                .and_then(|b| b.get("code"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some("http_error".to_string())),
            state: rec
                .as_ref()
                .and_then(|r| r.get("state"))
                .and_then(Value::as_str)
                .map(str::to_string),
            hold: rec
                .as_ref()
                .and_then(|r| r.get("holdReason"))
                .and_then(Value::as_str)
                .map(str::to_string),
            via: rec
                .as_ref()
                .and_then(|r| r.get("via"))
                .and_then(Value::as_str)
                .map(str::to_string),
            ..Default::default()
        };
    }
    let code = post
        .error
        .clone()
        .unwrap_or_else(|| "connect_error".to_string())
        .to_ascii_lowercase();
    if opts.detached_worker {
        // C1460 §1: the core is unreachable — the letter stays
        // queued for the core delivery loop. Never fall back to
        // direct terminal delivery from the independent worker.
        let rec = read_mail_record(root, role, &id);
        return DeliverOutcome {
            ok: false,
            id: Some(id.clone()),
            deduped: enqueued_deduped,
            transport: Some("queued".to_string()),
            code: Some(code),
            state: Some(
                rec
                    .as_ref()
                    .and_then(|r| r.get("state"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| "queued".to_string()),
            ),
            ..Default::default()
        };
    }
    if ["econnrefused", "ehostunreach", "enetunreach"].contains(&code.as_str()) {
        return local_deliver(Some(&code), deps);
    }
    let rec = read_mail_record(root, role, &id);
    DeliverOutcome {
        ok: false,
        id: Some(id.clone()),
        deduped: enqueued_deduped,
        transport: Some("error".to_string()),
        code: Some(code),
        state: rec
            .as_ref()
            .and_then(|r| r.get("state"))
            .and_then(Value::as_str)
            .map(str::to_string),
        hold: rec
            .as_ref()
            .and_then(|r| r.get("holdReason"))
            .and_then(Value::as_str)
            .map(str::to_string),
        via: rec
            .as_ref()
            .and_then(|r| r.get("via"))
            .and_then(Value::as_str)
            .map(str::to_string),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Inbox flush / pending-rotate-mail expiry (rotate.mjs:1596-1630)
// ---------------------------------------------------------------------------

/// Flush outcome (JS `{flushed, failed, corrupt, remaining}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlushOutcome {
    /// Migrated letters.
    pub flushed: i64,
    /// Failed count (always 0: the office never drops letters).
    pub failed: i64,
    /// Corrupt letters retained in place.
    pub corrupt: i64,
    /// Remaining count (always 0).
    pub remaining: i64,
}

/// JS `flushInboxQueue(root, role, _term, opts)` (rotate.mjs:1596):
/// migrate legacy `.inbox/` into the office and kick the courier.
pub fn flush_inbox_queue(
    root: &Path,
    role: &str,
    _term: &str,
    on_log: Option<&LogFn>,
) -> FlushOutcome {
    let migrated = migrate_legacy_handoffs(root, role);
    let _ = kick_mail_file(root, role);
    if (migrated.letters > 0 || migrated.skipped > 0)
        && let Some(log) = on_log {
            let detail = if migrated.skipped > 0 {
                format!("{} 封，坏信留置 {}（已唤醒投递员）", migrated.letters, migrated.skipped)
            } else {
                format!("{} 封（已唤醒投递员）", migrated.letters)
            };
            log(".inbox 迁移入邮局", &detail);
        }
    FlushOutcome {
        flushed: migrated.letters,
        failed: 0,
        corrupt: migrated.skipped,
        remaining: 0,
    }
}

/// Expire outcome (JS `{expired, skipped}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpireOutcome {
    /// Expired letter ids.
    pub expired: Vec<String>,
    /// Skipped letter ids.
    pub skipped: Vec<String>,
}

/// JS `expirePendingRotateMail(root, role, reason)` (rotate.mjs:1612):
/// dead-letter unread rotate notifications still safely queued.
pub fn expire_pending_rotate_mail(root: &Path, role: &str, reason: &str) -> ExpireOutcome {
    let mut out = ExpireOutcome::default();
    for letter in list_queue(root, role) {
        let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
        if from != "rotate" {
            continue;
        }
        let Some(id) = letter.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let state = letter.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "queued" && state != "escalated" {
            out.skipped.push(id);
            continue;
        }
        let mut patch = Map::new();
        patch.insert("state".to_string(), Value::String("dead".to_string()));
        patch.insert("deadReason".to_string(), Value::String(reason.to_string()));
        patch.insert("holdReason".to_string(), Value::Null);
        patch.insert("holdSince".to_string(), Value::Null);
        patch.insert("escalatedAt".to_string(), Value::Null);
        let dead = match transition_mail_checked(root, role, &id, &Value::Object(patch), Some("dead")) {
            Ok(v) => v,
            Err(_) => {
                // Write failure is not "already dead": skip honestly.
                out.skipped.push(id);
                continue;
            }
        };
        let is_dead = dead
            .as_ref()
            .and_then(|d| d.get("state"))
            .and_then(Value::as_str)
            == Some("dead");
        if !is_dead {
            out.skipped.push(id);
            continue;
        }
        let _ = append_mail_log(root, role, "dead", from, role, &id, reason, None);
        out.expired.push(id);
    }
    out
}

// ---------------------------------------------------------------------------
// Stale-blocker cleanup for a fresh session (rotate.mjs:994-1073)
// ---------------------------------------------------------------------------

const STALE_ROTATE_HOLD_REASONS: &[&str] = &[
    "system_notify_failed",
    "system_notify_manual",
    "courier_hold",
    "no_input_box",
    "manual_clear",
];

/// Cleanup outcome (JS `{deadSystem, clearedHolds, kept}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleBlockersOutcome {
    /// Stale system letters moved to dead.
    pub dead_system: Vec<String>,
    /// Letters whose stale hold was cleared.
    pub cleared_holds: Vec<String>,
    /// Kept letter ids.
    pub kept: Vec<String>,
}

/// JS `cleanupStaleRotateBlockersForNewSession(root, role, opts)`
/// (rotate.mjs:994).
pub fn cleanup_stale_rotate_blockers_for_new_session(
    root: &Path,
    role: &str,
    switch_start_ms: i64,
    new_native_id: Option<&str>,
    on_log: Option<&LogFn>,
) -> StaleBlockersOutcome {
    let mut out = StaleBlockersOutcome::default();
    if root.as_os_str().is_empty() || role.trim().is_empty() {
        return out;
    }
    let since = switch_start_ms;
    let new_id = normalize_native_id(new_native_id);
    for letter in list_queue(root, role) {
        let Some(id) = letter.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let is_first_sentence = letter.get("type").and_then(Value::as_str) == Some("rotate_first_sentence");
        let bound_id = normalize_native_id(letter.get("boundNativeId").and_then(Value::as_str));
        let ts = letter.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let is_current_round = is_first_sentence
            && ((since > 0 && ts >= since)
                || (new_id.is_some() && bound_id.is_some() && bound_id == new_id));
        if is_current_round {
            out.kept.push(id);
            continue;
        }
        let is_pre_switch = since <= 0 || ts <= since;
        let is_system = letter.get("system") == Some(&Value::Bool(true))
            || letter.get("type").and_then(Value::as_str) == Some("system");
        if is_system && is_pre_switch {
            let mut patch = Map::new();
            patch.insert("state".to_string(), Value::String("dead".to_string()));
            patch.insert("deadReason".to_string(), Value::String("rotate_cleared_stale_system".to_string()));
            patch.insert("holdReason".to_string(), Value::Null);
            patch.insert("holdSince".to_string(), Value::Null);
            patch.insert("escalatedAt".to_string(), Value::Null);
            patch.insert("attemptInFlight".to_string(), Value::Null);
            if let Ok(Some(merged)) =
                transition_mail_checked(root, role, &id, &Value::Object(patch), Some("dead"))
            {
                let _ = merged;
                out.dead_system.push(id.clone());
                let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
                let _ = append_mail_log(root, role, "dead", from, role, &id, "rotate_cleared_stale_system", None);
            }
            continue;
        }
        let hold = letter.get("holdReason").and_then(Value::as_str).unwrap_or("");
        let state_str = letter.get("state").and_then(Value::as_str).unwrap_or("");
        let delivery_state = letter.get("deliveryState").and_then(Value::as_str).unwrap_or("");
        if is_pre_switch
            && (STALE_ROTATE_HOLD_REASONS.contains(&hold)
                || state_str == "manual_clear"
                || delivery_state == "manual_clear")
        {
            let mut patch = Map::new();
            patch.insert("state".to_string(), Value::String("queued".to_string()));
            for key in [
                "holdReason",
                "holdSince",
                "escalatedAt",
                "attemptInFlight",
                "deliveryState",
                "notifiedAt",
                "lastNotifyAttemptAt",
                "notificationId",
                "notifiedVia",
                "notifiedTerm",
                "notifiedEngine",
            ] {
                patch.insert(key.to_string(), Value::Null);
            }
            if matches!(
                transition_mail_checked(root, role, &id, &Value::Object(patch), None),
                Ok(Some(_))
            ) {
                out.cleared_holds.push(id);
            }
        } else {
            out.kept.push(id);
        }
    }
    if !out.dead_system.is_empty() || !out.cleared_holds.is_empty() {
        let detail = serde_json::json!({
            "deadSystem": out.dead_system,
            "clearedHolds": out.cleared_holds,
            "kept": out.kept,
        })
        .to_string();
        let _ = append_rotate_log(root, role, "stale_blockers_cleared", &detail);
        if let Some(log) = on_log {
            log("换新会话清理遗留阻塞", &detail);
        }
    }
    out
}

/// Validate a role token for handoff paths is handled in `handoff`;
/// this helper exists so lock callers keep one import surface.
pub fn invalid_role_error(role: &str) -> codinghub_rpc_types::CoreRpcError {
    invalid_params(format!("非法角色名: {role}"))
}
