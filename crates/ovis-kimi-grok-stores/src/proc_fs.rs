//! Safe pure-Rust `/proc` helpers and JS-whitespace string trimming built on `js_blank`.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use js_blank::is_js_whitespace;

/// ECMAScript `String.prototype.trim()` using `js_blank::is_js_whitespace`.
#[inline]
#[must_use]
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// Regex character class matching the exact 25 ECMAScript WhiteSpace + LineTerminator code points.
pub(crate) const JS_WS_CLASS: &str = r"[\u0009\u000A\u000B\u000C\u000D\u0020\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000\uFEFF]";

/// Current wall-clock time in milliseconds since UNIX epoch.
#[must_use]
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Hostname of the current machine without spawning processes or using `unsafe`.
#[must_use]
pub(crate) fn current_hostname() -> String {
    if let Ok(raw) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(raw) = fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_default()
}

/// Checks whether a process with `pid` is alive on Linux via `<proc_root>/<pid>`.
#[must_use]
pub(crate) fn linux_process_alive(proc_root: &Path, pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    proc_root.join(pid.to_string()).exists()
}

/// Parses a numeric field from `<proc_root>/<pid>/stat` counted from the field
/// immediately after `(comm)` (0-based: `2` = pgrp, `19` = starttime).
#[must_use]
pub(crate) fn linux_stat_number(proc_root: &Path, pid: u64, field: usize) -> Option<u64> {
    let text = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let close = text.rfind(") ")?;
    let raw = text[close + 2..].split(' ').nth(field)?;
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val = raw.parse::<u64>().ok()?;
    // Match JS Number.isSafeInteger (<= 2^53 - 1).
    if val <= 9_007_199_254_740_991 {
        Some(val)
    } else {
        None
    }
}

/// Linux process birth time in milliseconds since epoch (`btime * 1000 + ticks * 10`).
#[must_use]
pub(crate) fn linux_process_started_at(proc_root: &Path, pid: u64) -> Option<i64> {
    let ticks = linux_stat_number(proc_root, pid, 19)?;
    let stat = fs::read_to_string(proc_root.join("stat")).ok()?;
    let boot = stat.lines().find_map(|line| {
        let rest = line.strip_prefix("btime ")?;
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        rest.parse::<i64>().ok()
    })?;
    let ticks_i64 = i64::try_from(ticks).ok()?;
    boot.checked_mul(1000)?
        .checked_add(ticks_i64.checked_mul(10)?)
}

/// Upper bound for Linux process start time in milliseconds since epoch, matching
/// `server/process-start.ts` `processStartUpperBound`.
#[must_use]
pub(crate) fn linux_process_start_upper_bound(proc_root: &Path, pid: u64) -> Option<f64> {
    let ticks = linux_stat_number(proc_root, pid, 19)? as f64;
    let uptime_raw = fs::read_to_string(proc_root.join("uptime")).ok()?;
    let uptime_sec: f64 = uptime_raw.split(' ').next()?.parse().ok()?;
    if !uptime_sec.is_finite() {
        return None;
    }
    let now = now_ms() as f64;
    Some(now - uptime_sec * 1000.0 + ticks * 10.0 + 10.0)
}

/// Linux process program identity: `<started_ms>\0<cmdline>`.
#[must_use]
pub(crate) fn linux_program_of(proc_root: &Path, pid: u64) -> Option<String> {
    let started = linux_process_started_at(proc_root, pid)?;
    let cmdline = fs::read_to_string(proc_root.join(pid.to_string()).join("cmdline")).ok()?;
    Some(format!("{started}\0{cmdline}"))
}

/// Returns `true` if `path` is strictly inside `root` (neither equal to `root` nor escaping via `..`).
#[must_use]
pub(crate) fn path_inside(root: &Path, path: &Path) -> bool {
    match path.strip_prefix(root) {
        Ok(rel) => !rel.as_os_str().is_empty(),
        Err(_) => false,
    }
}
