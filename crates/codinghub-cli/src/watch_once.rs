//! One-shot mail watcher (`codinghub watch-once`), replacing `watch-once.mjs`.
//! Sync std-only polling over `<dir>/signal.log` with `watch.pid`,
//! `watch.state.json`, and `watch.ack.jsonl` compatibility.

use crate::util;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TERMINATE_REQ: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    TERMINATE_REQ.store(true, Ordering::Relaxed);
}

fn cli_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    for (i, arg) in args.iter().enumerate() {
        if arg == name {
            return args.get(i + 1).map(String::as_str);
        }
        if let Some(rest) = arg.strip_prefix(&prefix) {
            return Some(rest);
        }
    }
    None
}

fn parse_u64_or(raw: Option<&str>, fallback: u64) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(fallback)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes process existence.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn read_live_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.rfind(')')?;
    stat[end + 1..].split_whitespace().nth(1)?.parse::<u32>().ok()
}

fn read_pid_file(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok().filter(|&p| p > 0)
}

fn append_ack(path: &Path, record: &Value) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).mode(0o600).open(path) {
        let _ = writeln!(f, "{record}");
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn read_complete_lines(path: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    if bytes.is_empty() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut parts: Vec<String> = text.split('\n').map(String::from).collect();
    parts.pop();
    parts
}

pub fn run_watch_once(args: &[String], env: &HashMap<String, String>) -> i32 {
    TERMINATE_REQ.store(false, Ordering::Relaxed);
    // SAFETY: handler only stores to an AtomicBool.
    unsafe {
        libc::signal(libc::SIGTERM, handle_term_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_term_signal as *const () as libc::sighandler_t);
    }
    let dir_raw = cli_value(args, "--dir")
        .or_else(|| env.get("CODINGHUB_WATCH_DIR").map(String::as_str))
        .unwrap_or("")
        .trim();
    if dir_raw.is_empty() {
        let _ = writeln!(std::io::stderr(), "WATCH-ERROR missing CODINGHUB_WATCH_DIR (or --dir <dir>)");
        return 2;
    }
    let poll_ms = parse_u64_or(
        cli_value(args, "--poll-ms").or_else(|| env.get("CODINGHUB_WATCH_POLL_MS").map(String::as_str)),
        100,
    ).max(20);
    let ttl_ms = parse_u64_or(
        cli_value(args, "--ttl-ms").or_else(|| env.get("CODINGHUB_WATCH_TTL_MS").map(String::as_str)),
        0,
    );
    let dir = Path::new(dir_raw);
    if !dir.exists() {
        let _ = fs::create_dir_all(dir);
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let (pid_path, state_path) = (dir.join("watch.pid"), dir.join("watch.state.json"));
    let (signal_path, ack_path) = (dir.join("signal.log"), dir.join("watch.ack.jsonl"));
    let (pid, initial_ppid) = (std::process::id(), unsafe { libc::getppid() } as u32);
    let prev_state: Option<Value> = fs::read_to_string(&state_path).ok().and_then(|s| serde_json::from_str(&s).ok());
    if let Some(old_pid) = read_pid_file(&pid_path) {
        if old_pid != pid && is_pid_alive(old_pid) {
            let live_ppid = read_live_ppid(old_pid);
            let live_comm = live_ppid.and_then(|p| fs::read_to_string(format!("/proc/{p}/comm")).ok());
            let prev_ppid = prev_state.as_ref().filter(|v| v.get("pid").and_then(Value::as_u64) == Some(old_pid as u64))
                .and_then(|v| v.get("ppid").and_then(Value::as_u64)).map(|v| v as u32);
            let state_orphan = prev_ppid.is_some_and(|pp| pp > 1 && (!is_pid_alive(pp) || live_ppid.is_some_and(|lp| lp != pp)));
            let is_systemd = live_comm.as_deref().is_some_and(|c| c.split_whitespace().collect::<String>() == "systemd");
            if live_ppid == Some(1) || is_systemd || state_orphan {
                unsafe { libc::kill(old_pid as libc::pid_t, libc::SIGTERM); }
                let _ = fs::remove_file(&pid_path);
                let _ = writeln!(std::io::stderr(), "WATCH-TAKEOVER-ORPHAN oldPid={old_pid}");
            } else {
                let _ = writeln!(std::io::stderr(), "WATCH-ALREADY-ARMED pid={old_pid}");
                return 0;
            }
        } else {
            let _ = fs::remove_file(&pid_path);
        }
    }
    let mut cursor = prev_state.as_ref().and_then(|v| v.get("cursor")).and_then(Value::as_u64).unwrap_or(0) as usize;
    let armed_at = util::now_iso();
    let mut state = json!({ "pid": pid, "ppid": initial_ppid, "armedAt": armed_at, "heartbeatAt": armed_at, "cursor": cursor, "state": "armed" });
    let _ = util::write_atomic_0600(&state_path, &state.to_string(), false);
    let _ = util::write_atomic_0600(&pid_path, &pid.to_string(), false);
    let heartbeat_iv = Duration::from_millis((poll_ms * 5).clamp(250, 5000));
    let poll_iv = Duration::from_millis(poll_ms);
    let started = Instant::now();
    let mut last_hb = Instant::now();
    let finish = |output: Option<&str>, event: Option<&str>, id: Option<&str>, exit_state: &str, state: &mut Value| -> i32 {
        if let Some(ev) = event {
            append_ack(&ack_path, &json!({ "ts": util::now_iso(), "id": id, "pid": pid, "event": ev }));
        }
        state["state"] = json!(exit_state);
        let _ = util::write_atomic_0600(&state_path, &state.to_string(), false);
        if read_pid_file(&pid_path).is_none_or(|owner| owner == pid) {
            let _ = fs::remove_file(&pid_path);
        }
        if let Some(line) = output {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
        0
    };
    loop {
        if TERMINATE_REQ.load(Ordering::Relaxed) {
            return finish(None, None, None, "terminated", &mut state);
        }
        if initial_ppid > 1 && (unsafe { libc::getppid() } as u32 != initial_ppid || !is_pid_alive(initial_ppid)) {
            return finish(None, None, None, "orphan_exit", &mut state);
        }
        if ttl_ms > 0 && started.elapsed().as_millis() >= ttl_ms as u128 {
            return finish(None, Some("timeout"), None, "timeout", &mut state);
        }
        if last_hb.elapsed() >= heartbeat_iv {
            state["heartbeatAt"] = json!(util::now_iso());
            let _ = util::write_atomic_0600(&state_path, &state.to_string(), false);
            last_hb = Instant::now();
        }
        let lines = read_complete_lines(&signal_path);
        while cursor < lines.len() {
            let line = &lines[cursor];
            cursor += 1;
            state["cursor"] = json!(cursor);
            let _ = util::write_atomic_0600(&state_path, &state.to_string(), false);
            if !line.starts_with("NEWMAIL") {
                append_ack(&ack_path, &json!({ "ts": util::now_iso(), "id": Value::Null, "pid": pid, "event": "skipped" }));
                continue;
            }
            let id = line.strip_prefix("NEWMAIL")
                .filter(|r| r.starts_with(char::is_whitespace))
                .and_then(|r| r.split_whitespace().next());
            return finish(Some(line), Some("fired"), id, "fired", &mut state);
        }
        thread::sleep(poll_iv);
    }
}
