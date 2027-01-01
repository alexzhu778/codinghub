//! Headless pane runner (`_pane`) and orphan reaping, ported from
//! `scripts/subcli/runner.mjs` (Stage 083 S5 / D7, Stage 134 S1a).
//!
//! The runner: marks the job running, launches the child CLI
//! (process-group isolated), streams stdout to `events-<n>.jsonl`
//! and stderr to `stderr-<n>.log` while summarising into
//! `pane.log`, enforces wall-clock timeout and stall windows,
//! parses events/usage via [`crate::adapters`], re-runs the
//! `verify` suite on a clean stop, auto-commits write worktrees,
//! and settles `result.md`/`card.md`/`meta.json` under the job lock
//! (a `cancelled` meta is never overwritten — cancel wins).
//!
//! Mail delivery: when a `run --wait` waiter pid is alive the job
//! notifies as `waiter`; otherwise completion goes through the
//! injected [`MailNotifier`] (`notify=mail` + landed `mailId`).
//! With no notifier injected (or a failed delivery) the job
//! honestly records `notify="failed"` — never a fake `"none"` —
//! until the total-assembly wave wires the real mail crate in.

use crate::adapters::{
    ErrorClass, ParsedUsage, build_subcli_argv, build_subcli_env, classify_error,
    detect_needs_context, parse_events_text,
};
use crate::card::write_job_outputs;
use crate::error::{SubcliError, SubcliResult};
use crate::jobs::{
    JobPaths, Roster, VerifiedCaller, is_native_copy_job, job_paths,
    now_iso, now_ms, opt_str, opt_value, pid_alive, read_job_meta, read_wait_lock,
    update_job_meta_locked, with_job_lock,
};
use crate::policy::{
    ResolvePolicyOpts, ResolvedPolicy, parse_subcli_policy, policy_path_for_install,
    resolve_subcli_policy_from,
};
use crate::redact::redact_secrets;
use crate::taskfile::{build_initial_prompt, find_out_of_scope_files, parse_task_markdown};
use crate::worktree::{
    changed_files as wt_changed_files, commit_worktree, diff_stat as wt_diff_stat,
    CommitWorktreeOpts,
};
use codinghub_rpc_types::subcli::{
    SubcliCancelResult, SubcliJobMeta, SubcliReapResult, SubcliReapedItem, SubcliRole,
    SubcliVerifyResult,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

/// Default subcli command surface recorded on cards (C1410 #12:
/// the installed `codinghub subcli` CLI, not a relative script).
pub const DEFAULT_SUBCLI_SCRIPT_PATH: &str = "codinghub subcli";

fn env_ms(env: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    env.get(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as u64)
}

fn resolve_timeout_ms(env: &BTreeMap<String, String>, task_timeout_minutes: i64) -> u64 {
    env_ms(env, "CODINGHUB_SUBCLI_TIMEOUT_MS")
        .unwrap_or_else(|| (task_timeout_minutes.max(1) as u64) * 60_000)
}

fn resolve_stall_ms(env: &BTreeMap<String, String>, stall_minutes: i64) -> u64 {
    env_ms(env, "CODINGHUB_SUBCLI_STALL_MS")
        .unwrap_or_else(|| (stall_minutes.max(1) as u64) * 60_000)
}

fn resolve_retry_wait_ms(env: &BTreeMap<String, String>, attempt: i64) -> u64 {
    if let Some(raw) = env.get("CODINGHUB_SUBCLI_RETRY_WAIT_MS")
        && let Ok(n) = raw.trim().parse::<f64>()
            && n.is_finite()
            && n >= 0.0
        {
            return n as u64;
        }
    30_000 * attempt.max(1) as u64
}

/// 429 re-dispatch wait (env override, else roster seconds, else 180s).
pub fn resolve_rate_limit_wait_ms(
    env: &BTreeMap<String, String>,
    rate_limit_wait_seconds: Option<i64>,
) -> u64 {
    if let Some(raw) = env.get("CODINGHUB_SUBCLI_RATE_LIMIT_WAIT_MS")
        && let Ok(n) = raw.trim().parse::<f64>()
            && n.is_finite()
            && n >= 0.0
        {
            return n as u64;
        }
    let seconds = rate_limit_wait_seconds.filter(|s| *s >= 0).unwrap_or(180);
    (seconds as u64) * 1000
}

fn resolve_verify_timeout_ms(env: &BTreeMap<String, String>) -> u64 {
    env_ms(env, "CODINGHUB_SUBCLI_VERIFY_TIMEOUT_MS").unwrap_or(30 * 60_000)
}

fn resolve_kill_grace_ms(env: &BTreeMap<String, String>) -> u64 {
    env_ms(env, "CODINGHUB_SUBCLI_KILL_GRACE_MS").unwrap_or(5000)
}

/// Binary override for a CLI (`CODINGHUB_SUBCLI_BIN_<CLI>`).
pub fn resolve_bin_override(env: &BTreeMap<String, String>, cli: &str, default_bin: &str) -> String {
    let key = format!(
        "CODINGHUB_SUBCLI_BIN_{}",
        cli.to_uppercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
    );
    env.get(&key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_bin.to_string())
}

fn signal_number(signal: &str) -> Option<libc::c_int> {
    match signal {
        "TERM" | "SIGTERM" => Some(libc::SIGTERM),
        "KILL" | "SIGKILL" => Some(libc::SIGKILL),
        "INT" | "SIGINT" => Some(libc::SIGINT),
        _ => None,
    }
}

/// Sends a signal to a process group via `libc::kill` (never an
/// external `kill` child process): process group first
/// (`-(pid)`), single pid as fallback. Pids <= 1 are never
/// signalled (a `-1` group kill would broadcast).
fn send_signal(pid: i64, signal: &str) -> bool {
    if pid <= 1 {
        return false;
    }
    let Some(sig) = signal_number(signal) else {
        return false;
    };
    // SAFETY: plain kill(2) syscalls on validated positive pids.
    unsafe {
        if libc::kill(-(pid as i32), sig) == 0 {
            return true;
        }
        libc::kill(pid as i32, sig) == 0
    }
}

/// Kills a process group: SIGTERM, grace poll, then SIGKILL.
/// SIGKILL is sent at the deadline whenever the leader is still
/// alive — even if SIGTERM itself failed — so no orphan process
/// group is ever left behind.
pub fn kill_process_group(pid: i64, grace_ms: u64) {
    if pid <= 1 {
        return;
    }
    send_signal(pid, "TERM");
    let deadline = Instant::now() + Duration::from_millis(grace_ms);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if pid_alive(pid) {
        send_signal(pid, "KILL");
    }
}

// ---------------------------------------------------------------------
// _pane SIGTERM/SIGINT handling (legacy runner.mjs onSignal):
// the handler sets a global atomic flag and immediately SIGTERMs
// the active child process group; a watchdog escalates to SIGKILL
// once the kill grace (capped at 500 ms like the legacy timer)
// elapses, so a pane exit never orphans the child group.
// ---------------------------------------------------------------------

static SIGNAL_RECEIVED: AtomicBool = AtomicBool::new(false);
static SIGNAL_KILL_SENT: AtomicBool = AtomicBool::new(false);
static ACTIVE_CHILD_PID: AtomicI64 = AtomicI64::new(0);
static SIGNAL_KILL_GRACE_MS: AtomicU64 = AtomicU64::new(5000);
static SIGNAL_FIRST_SEEN_MS: AtomicI64 = AtomicI64::new(0);
static SIGNAL_WATCHDOG_ONCE: Once = Once::new();

/// Whether a SIGTERM/SIGINT has been received by this pane.
pub fn pane_signal_received() -> bool {
    SIGNAL_RECEIVED.load(Ordering::SeqCst)
}

fn set_active_child_pid(pid: i64) {
    ACTIVE_CHILD_PID.store(pid, Ordering::SeqCst);
}

extern "C" fn pane_signal_handler(sig: libc::c_int) {
    SIGNAL_RECEIVED.store(true, Ordering::SeqCst);
    let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
    if pid > 1 {
        // SAFETY: kill(2) is async-signal-safe; group first.
        unsafe {
            if libc::kill(-(pid as i32), sig) == -1 {
                let _ = libc::kill(pid as i32, sig);
            }
        }
    }
}

fn signal_watchdog_loop() -> ! {
    loop {
        std::thread::sleep(Duration::from_millis(10));
        if !SIGNAL_RECEIVED.load(Ordering::SeqCst) || SIGNAL_KILL_SENT.load(Ordering::SeqCst) {
            continue;
        }
        let now = now_ms();
        let first = SIGNAL_FIRST_SEEN_MS.load(Ordering::SeqCst);
        if first == 0 {
            SIGNAL_FIRST_SEEN_MS.store(now, Ordering::SeqCst);
            continue;
        }
        let grace = SIGNAL_KILL_GRACE_MS.load(Ordering::SeqCst).min(500);
        if now - first < grace as i64 {
            continue;
        }
        let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
        if pid > 1 {
            // SAFETY: kill(2) from the watchdog thread.
            unsafe {
                if libc::kill(-(pid as i32), libc::SIGKILL) == -1 {
                    let _ = libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        }
        SIGNAL_KILL_SENT.store(true, Ordering::SeqCst);
    }
}

/// Installs the pane SIGTERM/SIGINT handlers via `libc::signal`
/// and starts the escalation watchdog (once per process).
pub fn install_pane_signal_handlers(kill_grace_ms: u64) {
    SIGNAL_KILL_GRACE_MS.store(kill_grace_ms, Ordering::SeqCst);
    SIGNAL_RECEIVED.store(false, Ordering::SeqCst);
    SIGNAL_KILL_SENT.store(false, Ordering::SeqCst);
    SIGNAL_FIRST_SEEN_MS.store(0, Ordering::SeqCst);
    ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);
    // SAFETY: handler is a plain extern "C" fn using only atomic
    // stores and kill(2).
    unsafe {
        libc::signal(libc::SIGTERM, pane_signal_handler as *const () as usize);
        libc::signal(libc::SIGINT, pane_signal_handler as *const () as usize);
    }
    SIGNAL_WATCHDOG_ONCE.call_once(|| {
        std::thread::spawn(signal_watchdog_loop);
    });
}

/// Completion-mail delivery port. Implemented by the total
/// assembly (codinghub-mail) and injected into `run_pane` /
/// `SubcliService` from outside; tests inject fakes. Returns the
/// landed mail id on success.
pub trait MailNotifier: Send + Sync {
    /// Delivers the completion card mail for a finished job and
    /// returns the landed mail id.
    fn notify_subcli_done(
        &self,
        project_root: &Path,
        meta: &SubcliJobMeta,
        card_text: &str,
    ) -> Result<String, String>;
}

/// Settles the `notify`/`mailId` pair for a finished job:
/// live waiter -> `waiter`; injected notifier success -> `mail`
/// with the landed id; missing/failing notifier -> `failed`
/// (honest failure, never `none`, and the error is logged).
fn deliver_notification(
    project_root: &Path,
    meta: &SubcliJobMeta,
    card_text: &str,
    paths: &JobPaths,
    notifier: Option<&Arc<dyn MailNotifier>>,
) -> (String, Option<String>) {
    if let Some(pid) = read_wait_lock(&paths.dir)
        && pid_alive(pid)
    {
        return ("waiter".to_string(), None);
    }
    match notifier {
        Some(notifier) => match notifier.notify_subcli_done(project_root, meta, card_text) {
            Ok(mail_id) => ("mail".to_string(), Some(mail_id)),
            Err(err) => {
                append_pane_log(
                    &paths.pane_log,
                    &format!("完成通知投信失败（notify=failed）: {err}"),
                );
                ("failed".to_string(), None)
            }
        },
        None => ("failed".to_string(), None),
    }
}

fn append_pane_log(pane_log_path: &Path, text: &str) {
    let line = format!("[{}] {}\n", now_iso(), redact_secrets(text));
    let _ = std::io::stdout().write_all(line.as_bytes());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(pane_log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn summarize_event_line(cli: &str, raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let ev: Value = serde_json::from_str(trimmed).ok()?;
    let adapter = crate::adapters::subcli_spec(cli)
        .map(|s| s.adapter)
        .unwrap_or_else(|| cli.to_string());
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if adapter == "opencode" {
        let part = ev.get("part");
        if ev_type == "tool_use" {
            if let Some(tool) = part.and_then(|p| p.get("tool")).and_then(Value::as_str) {
                let status = part
                    .and_then(|p| p.get("state"))
                    .and_then(|s| s.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("ok");
                return Some(format!("tool: {tool} ({status})"));
            }
            return None;
        }
        if ev_type == "text" {
            let text = part
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !flat.is_empty() {
                return Some(format!("text: {}", flat.chars().take(200).collect::<String>()));
            }
            return None;
        }
        if ev_type == "step_finish" {
            let reason = part
                .and_then(|p| p.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return Some(format!("step_finish: {reason}"));
        }
        if ev_type == "error" {
            let msg = ev
                .get("error")
                .and_then(|e| e.as_str().map(str::to_string))
                .or_else(|| {
                    ev.get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .or_else(|| ev.get("message").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "error".to_string());
            return Some(format!("error: {}", msg.chars().take(200).collect::<String>()));
        }
        return None;
    }
    match ev_type {
        "session" => ev
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| format!("session: {id}")),
        "tool_execution_start" => Some(format!(
            "tool start: {}",
            ev.get("toolName").and_then(Value::as_str).unwrap_or("unknown")
        )),
        "tool_execution_end" => Some(format!(
            "tool end: {}{}",
            ev.get("toolName").and_then(Value::as_str).unwrap_or("unknown"),
            if ev.get("isError").and_then(Value::as_bool).unwrap_or(false) {
                " (error)"
            } else {
                ""
            }
        )),
        "message_end" => {
            let role_ok = ev
                .get("message")
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("assistant");
            if !role_ok {
                return None;
            }
            let message = ev.get("message")?;
            let text: String = message
                .get("content")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
                .unwrap_or_default();
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let sr = message
                .get("stopReason")
                .and_then(Value::as_str)
                .map(|s| format!(" [{s}]"))
                .unwrap_or_default();
            if !flat.is_empty() {
                Some(format!(
                    "assistant{sr}: {}",
                    flat.chars().take(200).collect::<String>()
                ))
            } else { message.get("errorMessage").and_then(Value::as_str).map(|err| format!(
                    "assistant error{sr}: {}",
                    err.chars().take(200).collect::<String>()
                )) }
        }
        "auto_retry_start" => Some("auto_retry_start".to_string()),
        "auto_retry_end" => Some(format!(
            "auto_retry_end: success={}",
            ev.get("success").and_then(Value::as_bool).unwrap_or(false)
        )),
        "agent_settled" => Some("agent_settled".to_string()),
        _ => None,
    }
}

fn build_retry_prompt(reason: &str, verify_failure_tail: &str) -> String {
    match reason {
        "timeout" => "上一次执行因超时中断（timeout），请从当前进度继续完成剩余任务。".to_string(),
        "stall" => "上一次执行长时间无输出停滞（stall），请调整方法并继续完成任务。".to_string(),
        "crash" => "上一次执行意外中断（crash），请检查当前状态并继续完成任务。".to_string(),
        "api_error" => "上一次因临时接口错误中断（api_error），请继续完成当前任务。".to_string(),
        "truncated" => "上一次输出因长度限制被截断（length），请接着上次内容继续完成剩余工作。".to_string(),
        "verify_failed" => format!(
            "上一次验收命令未通过（verify_failed），失败命令与输出末 60 行如下，请修复后重试：\n{verify_failure_tail}"
        ),
        _ => "请继续完成当前任务。".to_string(),
    }
}

fn merge_usage(acc: &ParsedUsage, delta: &ParsedUsage) -> ParsedUsage {
    ParsedUsage {
        input: acc.input + delta.input,
        output: acc.output + delta.output,
        cache_read: acc.cache_read + delta.cache_read,
        cache_write: acc.cache_write + delta.cache_write,
        reasoning: acc.reasoning + delta.reasoning,
        total_tokens: acc.total_tokens + delta.total_tokens,
        cost: acc.cost + delta.cost,
    }
}

fn redact_text_file_in_place(file_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(file_path) else {
        return false;
    };
    let redacted = redact_secrets(&raw);
    if redacted == raw {
        return false;
    }
    std::fs::write(file_path, redacted).is_ok()
}

/// Redacts session `observed-*.json` files the child wrote itself.
pub fn redact_observed_session_files(session_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(session_dir) else {
        return 0;
    };
    let mut rewritten = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_observed = name.starts_with("observed-") && name.ends_with(".json");
        if is_observed && redact_text_file_in_place(&entry.path()) {
            rewritten += 1;
        }
    }
    rewritten
}

struct AttemptOutcome {
    timed_out: bool,
    stalled: bool,
    spawn_error: Option<String>,
    cancelled: bool,
}

struct StreamState {
    last_output_ms: i64,
}

fn spawn_attempt(params: &AttemptParams) -> AttemptOutcome {
    let events_path = &params.events_path;
    let stderr_path = &params.stderr_path;
    let _events_keep = match std::fs::File::create(events_path) {
        Ok(f) => f,
        Err(err) => {
            return AttemptOutcome {
                timed_out: false,
                stalled: false,
                spawn_error: Some(err.to_string()),
                cancelled: false,
            };
        }
    };
    let mut stderr_file = match std::fs::File::create(stderr_path) {
        Ok(f) => f,
        Err(err) => {
            return AttemptOutcome {
                timed_out: false,
                stalled: false,
                spawn_error: Some(err.to_string()),
                cancelled: false,
            };
        }
    };

    let mut command = Command::new(&params.bin);
    command
        .args(&params.argv)
        .current_dir(&params.cwd)
        .env_clear()
        .envs(params.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child: Child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = writeln!(stderr_file, "[spawn error] {}", redact_secrets(&err.to_string()));
            return AttemptOutcome {
                timed_out: false,
                stalled: false,
                spawn_error: Some(err.to_string()),
                cancelled: false,
            };
        }
    };
    let child_pid = child.id() as i64;
    set_active_child_pid(child_pid);
    let _ = update_job_meta_locked(&params.job_dir, |cur| {
        cur.child_pid = Some(Some(child_pid));
    });

    let state = Arc::new(Mutex::new(StreamState {
        last_output_ms: now_ms(),
    }));
    let cli_for_thread = params.cli.clone();
    let pane_log_for_thread = params.pane_log.clone();

    let stdout_thread = {
        let state = Arc::clone(&state);
        let events_path_thread = params.events_path.clone();
        let mut stdout = child.stdout.take();
        std::thread::spawn(move || {
            let mut events_writer = match std::fs::File::create(&events_path_thread) {
                Ok(f) => f,
                Err(_) => return,
            };
            let Some(out) = stdout.as_mut() else {
                return;
            };
            let mut buf = [0u8; 8192];
            let mut line_buf = String::new();
            loop {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let _ = events_writer.write_all(redact_secrets(&text).as_bytes());
                        line_buf.push_str(&text);
                        while let Some(idx) = line_buf.find('\n') {
                            let line: String = line_buf.drain(..=idx).collect();
                            if !line.trim().is_empty() {
                                if let Ok(mut st) = state.lock() {
                                    st.last_output_ms = now_ms();
                                }
                                if let Some(summary) =
                                    summarize_event_line(&cli_for_thread, &line)
                                {
                                    append_pane_log(&pane_log_for_thread, &summary);
                                }
                            }
                        }
                    }
                }
            }
            if !line_buf.trim().is_empty()
                && let Some(summary) = summarize_event_line(&cli_for_thread, &line_buf) {
                    append_pane_log(&pane_log_for_thread, &summary);
                }
        })
    };
    let stderr_thread = {
        let mut stderr = child.stderr.take();
        let stderr_path = params.stderr_path.clone();
        std::thread::spawn(move || {
            let mut writer = match std::fs::File::create(&stderr_path) {
                Ok(f) => f,
                Err(_) => return,
            };
            let Some(err_stream) = stderr.as_mut() else {
                return;
            };
            let mut buf = [0u8; 8192];
            loop {
                match err_stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let _ = writer.write_all(redact_secrets(&text).as_bytes());
                    }
                }
            }
        })
    };

    let start_ms = now_ms();
    let mut timed_out = false;
    let mut stalled = false;
    let mut cancelled = false;
    let mut spawn_error: Option<String> = None;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                let now = now_ms();
                if !timed_out && now - start_ms >= params.timeout_ms as i64 {
                    timed_out = true;
                    append_pane_log(
                        &params.pane_log,
                        &format!(
                            "wall-clock timeout after {}ms; killing pgid {child_pid}",
                            params.timeout_ms
                        ),
                    );
                    kill_process_group(child_pid, params.kill_grace_ms);
                }
                if !stalled {
                    let last = state
                        .lock()
                        .map(|st| st.last_output_ms)
                        .unwrap_or(start_ms);
                    if now - last >= params.stall_ms as i64 {
                        stalled = true;
                        append_pane_log(
                            &params.pane_log,
                            &format!(
                                "stall detected after {}ms; killing pgid {child_pid}",
                                params.stall_ms
                            ),
                        );
                        kill_process_group(child_pid, params.kill_grace_ms);
                    }
                }
                if !cancelled
                    && (pane_signal_received()
                        || read_job_meta(&params.job_dir)
                            .is_ok_and(|cur| cur.is_some_and(|m| m.status == "cancelled")))
                {
                    cancelled = true;
                    kill_process_group(child_pid, params.kill_grace_ms);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                spawn_error = Some(err.to_string());
                break;
            }
        }
    }
    set_active_child_pid(0);
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
    let _ = update_job_meta_locked(&params.job_dir, |cur| {
        cur.child_pid = Some(None);
    });
    AttemptOutcome {
        timed_out,
        stalled,
        spawn_error,
        cancelled,
    }
}

struct AttemptParams {
    bin: String,
    argv: Vec<String>,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    events_path: PathBuf,
    stderr_path: PathBuf,
    pane_log: PathBuf,
    cli: String,
    timeout_ms: u64,
    stall_ms: u64,
    kill_grace_ms: u64,
    job_dir: PathBuf,
}

struct WtInfo {
    diff_stat: String,
    changed_files: Vec<String>,
    out_of_scope_files: Vec<String>,
    commit_ok: bool,
    commit_error: Option<String>,
}

fn finalize_write_worktree(meta: &SubcliJobMeta) -> WtInfo {
    let empty = WtInfo {
        diff_stat: meta.diff_stat.clone(),
        changed_files: meta.changed_files.clone(),
        out_of_scope_files: meta.out_of_scope_files.clone(),
        commit_ok: true,
        commit_error: None,
    };
    if meta.role != SubcliRole::Write {
        return empty;
    }
    let Some(wt) = opt_str(&meta.worktree) else {
        return empty;
    };
    let wt_path = PathBuf::from(wt);
    if !wt_path.exists() {
        return empty;
    }
    let commit_res = commit_worktree(&CommitWorktreeOpts {
        worktree_dir: wt_path.clone(),
        job_id: meta.job.clone(),
        subcli_name: meta.subcli.clone(),
        title: if meta.title.is_empty() {
            meta.job.clone()
        } else {
            meta.title.clone()
        },
        seeded_paths: meta.seeded_paths.clone(),
    });
    let (commit_ok, commit_error) = match &commit_res {
        Ok(_) => (true, None),
        Err(err) => (
            false,
            Some(
                err.reason
                    .clone()
                    .unwrap_or_else(|| err.message.clone()),
            ),
        ),
    };
    let base_sha = opt_str(&meta.base_sha).map(str::to_string);
    let diff_stat = wt_diff_stat(&wt_path, base_sha.as_deref())
        .unwrap_or_else(|_| String::new());
    let changed = wt_changed_files(&wt_path, base_sha.as_deref()).unwrap_or_default();
    let oos = find_out_of_scope_files(&changed, &meta.files);
    WtInfo {
        diff_stat,
        changed_files: changed,
        out_of_scope_files: oos,
        commit_ok,
        commit_error,
    }
}

struct VerifyOutcome {
    all_passed: bool,
    results: Vec<SubcliVerifyResult>,
    failure_tail: String,
}

fn run_single_verify(
    cmd_str: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout_ms: u64,
    kill_grace_ms: u64,
) -> (i64, bool, u64, String, String) {
    let start = Instant::now();
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(cmd_str)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child: Child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            return (
                1,
                false,
                start.elapsed().as_millis() as u64,
                String::new(),
                format!("[spawn error] {err}"),
            );
        }
    };
    let child_pid = child.id() as i64;
    set_active_child_pid(child_pid);
    let out_buf = Arc::new(Mutex::new(String::new()));
    let err_buf = Arc::new(Mutex::new(String::new()));
    let out_thread = {
        let buf = Arc::clone(&out_buf);
        let mut stream = child.stdout.take();
        std::thread::spawn(move || {
            let Some(s) = stream.as_mut() else { return };
            let mut chunk = [0u8; 8192];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut b) = buf.lock() {
                            b.push_str(&String::from_utf8_lossy(&chunk[..n]));
                        }
                    }
                }
            }
        })
    };
    let err_thread = {
        let buf = Arc::clone(&err_buf);
        let mut stream = child.stderr.take();
        std::thread::spawn(move || {
            let Some(s) = stream.as_mut() else { return };
            let mut chunk = [0u8; 8192];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut b) = buf.lock() {
                            b.push_str(&String::from_utf8_lossy(&chunk[..n]));
                        }
                    }
                }
            }
        })
    };
    let mut timed_out = false;
    let status_code: i64 = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().map(i64::from).unwrap_or(1),
            Ok(None) => {
                if start.elapsed().as_millis() as u64 >= timeout_ms && !timed_out {
                    timed_out = true;
                    kill_process_group(child_pid, kill_grace_ms);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break 1,
        }
    };
    set_active_child_pid(0);
    let _ = out_thread.join();
    let _ = err_thread.join();
    let stdout = out_buf.lock().map(|b| b.clone()).unwrap_or_default();
    let stderr = err_buf.lock().map(|b| b.clone()).unwrap_or_default();
    (
        if timed_out { 124 } else { status_code },
        timed_out,
        start.elapsed().as_millis() as u64,
        stdout,
        stderr,
    )
}

fn run_verify_suite(
    verify_cmds: &[String],
    attempt: i64,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    verify_log_path: &Path,
    timeout_ms: u64,
    kill_grace_ms: u64,
) -> SubcliResult<VerifyOutcome> {
    let mut results: Vec<SubcliVerifyResult> = Vec::new();
    let mut failed_chunks: Vec<String> = Vec::new();
    let mut all_passed = true;
    // verify.log failures propagate (legacy throw -> runner_error);
    // never swallowed.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(verify_log_path)
        .and_then(|mut f| writeln!(f, "=== attempt {attempt} verify ({}) ===", now_iso()))
        .map_err(SubcliError::from)?;
    for cmd_str in verify_cmds {
        let (exit_code, timed_out, duration_ms, stdout, stderr) =
            run_single_verify(cmd_str, cwd, env, timeout_ms, kill_grace_ms);
        results.push(SubcliVerifyResult {
            cmd: cmd_str.clone(),
            duration_ms: duration_ms as i64,
            exit_code,
            timed_out,
            extra: Default::default(),
        });
        let combined = format!("{stdout}\n{stderr}");
        let block = format!(
            "$ {cmd_str}\nexit={exit_code}{} ({duration_ms}ms)\n{}\n---\n",
            if timed_out { " (timeout)" } else { "" },
            combined.trim_end()
        );
        {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(verify_log_path)
                .map_err(SubcliError::from)?;
            writeln!(f, "{}", redact_secrets(&block)).map_err(SubcliError::from)?;
        }
        if exit_code != 0 {
            all_passed = false;
            let lines: Vec<&str> = combined.lines().collect();
            let tail_start = lines.len().saturating_sub(60);
            let tail = redact_secrets(&lines[tail_start..].join("\n"));
            failed_chunks.push(format!("命令: {cmd_str} (exit {exit_code})\n{tail}"));
        }
    }
    Ok(VerifyOutcome {
        all_passed,
        results,
        failure_tail: failed_chunks.join("\n\n"),
    })
}

/// Resolves the effective policy for one job (spawn gate + runner
/// re-check share this). C1410 #3: only an explicitly injected
/// policy path (service config / `CODINGHUB_SUBCLI_POLICY_PATH`)
/// or the installed `<install_root>/config/subcli-policy.toml`
/// (explicit `install_root` or `CODINGHUB_INSTALL_ROOT`) is
/// honored. A project-local `config/subcli-policy.toml` and any
/// embedded default are gone — a missing/unresolvable policy
/// rejects dispatch instead of guessing.
pub fn resolve_policy_for_job(
    _project_root: &Path,
    policy_path: Option<&Path>,
    install_root: Option<&Path>,
    env: &BTreeMap<String, String>,
    opts: &ResolvePolicyOpts,
) -> Result<ResolvedPolicy, String> {
    let explicit: Option<PathBuf> = policy_path
        .map(Path::to_path_buf)
        .or_else(|| {
            env.get("CODINGHUB_SUBCLI_POLICY_PATH")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
    let installed: Option<PathBuf> = install_root
        .filter(|r| !r.as_os_str().is_empty())
        .map(policy_path_for_install)
        .or_else(|| {
            env.get("CODINGHUB_INSTALL_ROOT")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(|s| policy_path_for_install(Path::new(&s)))
        });
    let chosen = explicit.or(installed);
    let Some(path) = chosen else {
        return Err(
            "codinghub subcli 策略文件未显式注入且未配置安装目录（install_root），拒绝派发"
                .to_string(),
        );
    };
    let text = std::fs::read_to_string(&path).map_err(|err| {
        format!(
            "codinghub subcli 策略文件不存在或不可读：{}（{err}）",
            path.display()
        )
    })?;
    let policy = parse_subcli_policy(&text, &path).map_err(|e| e.message)?;
    resolve_subcli_policy_from(&policy, opts)
        .map_err(|reject| format!("{}: {}", reject.code, reject.error))
}

fn wait_cancellable(job_dir: &Path, total_ms: u64) -> bool {
    // Returns true when cancelled (meta or pane signal) during wait.
    let start = Instant::now();
    loop {
        if pane_signal_received() {
            return true;
        }
        if let Ok(Some(cur)) = read_job_meta(job_dir)
            && cur.status == "cancelled" {
                return true;
            }
        if start.elapsed().as_millis() as u64 >= total_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Pane entry (`_pane <job>`): runs one job to a terminal state.
/// `env` is the pane process environment snapshot (bin overrides,
/// timeout tuning knobs).
pub fn run_pane_with_env(
    project_root: &Path,
    job_id: &str,
    env: &BTreeMap<String, String>,
) -> SubcliResult<SubcliJobMeta> {
    run_pane_inner(project_root, job_id, env, None, None)
}

/// Pane entry with an explicit policy path override.
pub fn run_pane(
    project_root: &Path,
    job_id: &str,
    env: &BTreeMap<String, String>,
    policy_path: Option<&Path>,
) -> SubcliResult<SubcliJobMeta> {
    run_pane_inner(project_root, job_id, env, policy_path, None)
}

/// Pane entry with an injected completion-mail notifier.
pub fn run_pane_with_env_and_notifier(
    project_root: &Path,
    job_id: &str,
    env: &BTreeMap<String, String>,
    notifier: Option<Arc<dyn MailNotifier>>,
) -> SubcliResult<SubcliJobMeta> {
    run_pane_inner(project_root, job_id, env, None, notifier)
}

/// Pane entry with policy override plus injected mail notifier.
pub fn run_pane_with_notifier(
    project_root: &Path,
    job_id: &str,
    env: &BTreeMap<String, String>,
    policy_path: Option<&Path>,
    notifier: Option<Arc<dyn MailNotifier>>,
) -> SubcliResult<SubcliJobMeta> {
    run_pane_inner(project_root, job_id, env, policy_path, notifier)
}

fn run_pane_inner(
    project_root: &Path,
    job_id: &str,
    env: &BTreeMap<String, String>,
    policy_path: Option<&Path>,
    notifier: Option<Arc<dyn MailNotifier>>,
) -> SubcliResult<SubcliJobMeta> {
    install_pane_signal_handlers(resolve_kill_grace_ms(env));
    let root_abs = project_root.to_path_buf();
    let paths = job_paths(&root_abs, job_id);
    let meta0 = read_job_meta(&paths.dir)?.ok_or_else(|| {
        SubcliError::invalid_params(format!("任务 {job_id} 不存在: {}", paths.meta.display()))
    })?;
    // Shared final_text so the runner_error fallback below preserves
    // whatever the flow had already extracted (never a hardcoded "").
    let shared_final_text: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    match run_pane_flow(
        &paths,
        &root_abs,
        &meta0,
        env,
        policy_path,
        notifier.clone(),
        Arc::clone(&shared_final_text),
    ) {
        Ok(meta) => Ok(meta),
        Err(err) => {
            // Runner uncaught-error finalization (legacy catch path):
            // settle failed/runner_error with outputs; a cancelled
            // meta is always preserved.
            append_pane_log(&paths.pane_log, &format!("runner uncaught error: {err}"));
            let cur = read_job_meta(&paths.dir).ok().flatten().unwrap_or(meta0);
            if cur.status == "cancelled" {
                return Ok(cur);
            }
            let mut wt = WtInfo {
                diff_stat: cur.diff_stat.clone(),
                changed_files: cur.changed_files.clone(),
                out_of_scope_files: cur.out_of_scope_files.clone(),
                commit_ok: true,
                commit_error: None,
            };
            let mut note = String::new();
            if let Ok(info) = std::panic::catch_unwind(|| finalize_write_worktree(&cur)) {
                if !info.commit_ok {
                    note = format!(
                        "；worktree 提交失败（现场已保留）：{}",
                        info.commit_error.clone().unwrap_or_else(|| "commit_failed".to_string())
                    );
                }
                wt = info;
            }
            let error_message = format!("{}{note}", redact_secrets(&err.message));
            let ended_at = now_iso();
            let mut err_meta = cur.clone();
            err_meta.status = "failed".to_string();
            err_meta.reason = Some(Some("runner_error".to_string()));
            err_meta.error_message = Some(Some(error_message.clone()));
            err_meta.ended_at = Some(Some(ended_at.clone()));
            apply_wt_info(&mut err_meta, &wt);
            redact_observed_session_files(&paths.session_dir);
            let verify_log_text = std::fs::read_to_string(&paths.verify_log).unwrap_or_default();
            let preserved_final_text = shared_final_text
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let card_text = write_job_outputs(
                &paths,
                &err_meta,
                &preserved_final_text,
                &verify_log_text,
                &root_abs,
                DEFAULT_SUBCLI_SCRIPT_PATH,
            )
            .map(|(_result, card)| card)
            .unwrap_or_default();
            let (notify, mail_id) =
                deliver_notification(&root_abs, &err_meta, &card_text, &paths, notifier.as_ref());
            let finished = update_job_meta_locked(&paths.dir, |cur| {
                if cur.status == "cancelled" {
                    cur.runner_pid = Some(None);
                    cur.child_pid = Some(None);
                    cur.ended_at = cur.ended_at.clone().or(Some(Some(ended_at.clone())));
                    cur.notify = "none".to_string();
                    cur.mail_id = Some(None);
                    return;
                }
                cur.status = "failed".to_string();
                cur.reason = Some(Some("runner_error".to_string()));
                cur.error_message = Some(Some(error_message.clone()));
                cur.ended_at = Some(Some(ended_at.clone()));
                cur.resume_message = Some(None);
                cur.runner_pid = Some(None);
                cur.child_pid = Some(None);
                cur.notify = notify.clone();
                cur.mail_id = Some(mail_id.clone());
                apply_wt_info(cur, &wt);
            });
            match finished {
                Ok(meta) => Ok(meta),
                Err(_) => {
                    // Ultimate fallback: direct meta write, never
                    // leave a job stuck in running.
                    let mut fallback = cur;
                    if fallback.status != "cancelled" {
                        fallback.status = "failed".to_string();
                        fallback.reason = Some(Some("runner_error".to_string()));
                        fallback.error_message = Some(Some(error_message));
                        fallback.runner_pid = Some(None);
                        fallback.child_pid = Some(None);
                        fallback.ended_at = Some(Some(now_iso()));
                        let _ = crate::jobs::write_job_meta(&paths.dir, &fallback);
                    }
                    Err(err)
                }
            }
        }
    }
}

fn apply_wt_info(meta: &mut SubcliJobMeta, wt: &WtInfo) {
    // Unconditional overwrite — even an empty fresh diff_stat
    // replaces the stale stored one (legacy spread order).
    meta.diff_stat = wt.diff_stat.clone();
    meta.changed_files = wt.changed_files.clone();
    meta.out_of_scope_files = wt.out_of_scope_files.clone();
}

fn run_pane_flow(
    paths: &JobPaths,
    root_abs: &Path,
    meta_in: &SubcliJobMeta,
    env: &BTreeMap<String, String>,
    policy_path: Option<&Path>,
    notifier: Option<Arc<dyn MailNotifier>>,
    shared_final_text: Arc<Mutex<String>>,
) -> SubcliResult<SubcliJobMeta> {
    let roster: Option<Roster> = crate::jobs::parse_roster(root_abs).ok();
    let raw_task = std::fs::read_to_string(&paths.task)?;
    let role_override = meta_in.role.as_str().to_string();
    let default_timeout = roster
        .as_ref()
        .map(|r| r.subcli_config.timeout_minutes)
        .unwrap_or(60);
    let parsed_task = parse_task_markdown(
        &raw_task,
        &crate::taskfile::ParseTaskOpts {
            project_root: root_abs.to_path_buf(),
            role_override: Some(role_override),
            default_timeout_minutes: if default_timeout > 0 { default_timeout } else { 60 },
        },
    )?;

    // Policy (runner-side re-check; spawn already gated).
    let mut parent_position = opt_str(&meta_in.parent_position)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if parent_position.is_empty()
        && let Some(roster) = &roster
            && let Some(member) = roster
                .members
                .iter()
                .find(|m| m.name == meta_in.parent_name)
            {
                parent_position = member.position.trim().to_string();
            }
    if parent_position.is_empty() {
        parent_position = "default".to_string();
    }
    let task_network: Option<bool> = match &meta_in.network {
        Some(Some(Value::Bool(b))) => Some(*b),
        Some(Some(_)) => parsed_task.network,
        Some(None) => None,
        None => parsed_task.network.or(meta_in.network.as_ref().and_then(|o| {
            o.as_ref().and_then(Value::as_bool)
        })),
    };
    let adapter = crate::adapters::subcli_spec(&meta_in.cli)
        .map(|s| s.adapter)
        .unwrap_or_else(|| meta_in.cli.clone());
    let policy_opts = ResolvePolicyOpts {
        parent_position: parent_position.clone(),
        role: meta_in.role.as_str().to_string(),
        adapter: adapter.clone(),
        task_network,
        project_root: root_abs.to_path_buf(),
        worktree_dir: opt_str(&meta_in.worktree)
            .map(PathBuf::from)
            .unwrap_or_default(),
    };
    let resolved_policy: Result<ResolvedPolicy, String> =
        resolve_policy_for_job(root_abs, policy_path, None, env, &policy_opts);

    let config_max_attempts = roster
        .as_ref()
        .map(|r| r.subcli_config.max_attempts)
        .unwrap_or(0);
    let max_attempts = if meta_in.max_attempts > 0 {
        meta_in.max_attempts
    } else if config_max_attempts > 0 {
        config_max_attempts
    } else {
        3
    };
    let config_stall = roster
        .as_ref()
        .map(|r| r.subcli_config.stall_minutes)
        .unwrap_or(0);
    let meta_stall = opt_value(&meta_in.stall_minutes).copied().unwrap_or(0);
    let stall_minutes = if meta_stall > 0 {
        meta_stall
    } else if config_stall > 0 {
        config_stall
    } else {
        10
    };
    let meta_timeout = opt_value(&meta_in.timeout_minutes).copied().unwrap_or(0);
    let timeout_minutes = if meta_timeout > 0 {
        meta_timeout
    } else {
        parsed_task.timeout_minutes
    };
    let timeout_ms = resolve_timeout_ms(env, timeout_minutes);
    let stall_ms = resolve_stall_ms(env, stall_minutes);
    let rate_limit_wait_ms = resolve_rate_limit_wait_ms(
        env,
        roster.as_ref().and_then(|r| r.subcli_config.rate_limit_wait_seconds),
    );
    let verify_timeout_ms = resolve_verify_timeout_ms(env);
    let kill_grace_ms = resolve_kill_grace_ms(env);

    let exec_cwd: PathBuf = if meta_in.role == SubcliRole::Write {
        let wt = opt_str(&meta_in.worktree)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(wt) = wt else {
            return Err(SubcliError::io(format!(
                "写任务缺少 worktree（meta.worktree 为空），拒绝回退主仓执行: {}",
                meta_in.job
            )));
        };
        PathBuf::from(wt)
    } else {
        let rel = if !meta_in.cwd.trim().is_empty() {
            meta_in.cwd.clone()
        } else if !parsed_task.cwd.trim().is_empty() {
            parsed_task.cwd.clone()
        } else {
            "repo".to_string()
        };
        if Path::new(&rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            root_abs.join(rel)
        }
    };
    if !exec_cwd.exists() {
        // Never auto-create the execution directory (only the
        // cargo-target cache dir may be created, below).
        return Err(SubcliError::io(format!(
            "执行目录不存在，拒绝派发: {}",
            exec_cwd.display()
        )));
    }

    // Mark running (a pre-cancelled job returns untouched).
    let runner_pid = std::process::id() as i64;
    let mut pre_cancelled = false;
    let meta = with_job_lock(
        &paths.dir,
        Duration::from_secs(15),
        Duration::from_secs(5),
        || {
            let cur = read_job_meta(&paths.dir)?.ok_or_else(|| {
                SubcliError::not_found_cli(format!("任务元信息不存在: {}", paths.meta.display()))
            })?;
            if cur.status == "cancelled" {
                pre_cancelled = true;
                return Ok(cur);
            }
            let mut next = cur.clone();
            next.status = "running".to_string();
            next.reason = Some(None);
            next.runner_pid = Some(Some(runner_pid));
            next.child_pid = Some(None);
            if opt_str(&next.started_at).is_none() {
                next.started_at = Some(Some(now_iso()));
            }
            next.ended_at = Some(None);
            next.max_attempts = max_attempts;
            next.stall_minutes = Some(Some(stall_minutes));
            next.verify = Some(Some(parsed_task.verify.clone()));
            next.files = parsed_task.files.clone();
            crate::jobs::write_job_meta(&paths.dir, &next)?;
            Ok(next)
        },
    )?;
    if pre_cancelled {
        return Ok(meta);
    }

    let mut session_id: Option<String> = opt_str(&meta.session_id).map(str::to_string);
    let mut usage: ParsedUsage = crate::adapters::ParsedUsage {
        input: meta.usage.input,
        output: meta.usage.output,
        cache_read: meta.usage.cache_read,
        cache_write: meta.usage.cache_write,
        reasoning: meta.usage.reasoning,
        total_tokens: meta.usage.total_tokens,
        cost: meta.usage.cost.as_f64().unwrap_or(0.0),
    };
    let mut error_message: Option<String> = opt_str(&meta.error_message).map(str::to_string);
    let mut verify_results: Vec<SubcliVerifyResult> = meta.verify_results.clone();
    let mut attempts: i64 = meta.attempts;
    let mut last_reason: Option<String> = None;
    let mut verify_failure_tail = String::new();
    let mut final_status = "failed".to_string();
    let mut final_reason = "unknown".to_string();
    let mut rate_limit_retries: i64 = 0;
    let mut rate_limit_extra_run: i64 = 0;
    let mut rate_limit_redispatch = false;
    let mut final_text = String::new();

    let initial_prompt = build_initial_prompt(
        &parsed_task.body,
        &meta.job,
        meta.role.as_str(),
        &exec_cwd.to_string_lossy(),
        &parsed_task.verify,
        &parsed_task.files,
    );
    let pending_resume_msg = opt_str(&meta.resume_message)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let worktree_extra_env: BTreeMap<String, String> = if meta.role == SubcliRole::Write {
        opt_value(&meta.worktree_port)
            .filter(|p| **p > 0)
            .map(|p| {
                BTreeMap::from([(
                    "CODINGHUB_WORKTREE_PORT".to_string(),
                    p.to_string(),
                )])
            })
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let caller_cargo_target_dir = env
        .get("CARGO_TARGET_DIR")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let install_root_path: Option<PathBuf> = env
        .get("CODINGHUB_INSTALL_ROOT")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let roles_dir: Option<PathBuf> = crate::adapters::resolve_roles_dir(
        None,
        install_root_path.as_deref(),
    )
    .or_else(|| {
        env.get("CODINGHUB_ENGINES_JSON")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|ej| {
                Path::new(&ej)
                    .parent()
                    .map(|scripts| scripts.join("subcli").join("roles"))
            })
    })
    .or_else(|| {
        codinghub_engines::resolve_engines_json_path(Path::new(""), Path::new("")).and_then(
            |ej| {
                ej.parent()
                    .map(|scripts| scripts.join("subcli").join("roles"))
            },
        )
    });
    let role_file_name = format!("{}.md", meta.role.as_str());
    let role_prompt_file = roles_dir
        .as_ref()
        .map(|d| d.join(&role_file_name).to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("roles/{role_file_name}"));

    let mut attempt: i64 = 0;
    loop {
        attempt += 1;
        if attempt > max_attempts + rate_limit_extra_run {
            break;
        }
        let check_cancel = read_job_meta(&paths.dir).ok().flatten();
        if pane_signal_received()
            || check_cancel.as_ref().map(|m| m.status.as_str()) == Some("cancelled")
        {
            final_status = "cancelled".to_string();
            final_reason = "cancelled".to_string();
            break;
        }
        attempts = attempt;
        update_job_meta_locked(&paths.dir, |cur| {
            cur.attempts = attempt;
        })?;

        let (mode, prompt): (&str, String) = if rate_limit_redispatch {
            rate_limit_redispatch = false;
            let p = match &pending_resume_msg {
                Some(msg) => format!("{initial_prompt}\n\n[追问/补充信息]\n{msg}"),
                None => initial_prompt.clone(),
            };
            ("run", p)
        } else if attempt == 1 {
            match &pending_resume_msg {
                Some(msg) => {
                    if session_id.is_some() {
                        ("resume", msg.clone())
                    } else {
                        ("run", format!("{initial_prompt}\n\n[追问/补充信息]\n{msg}"))
                    }
                }
                None => ("run", initial_prompt.clone()),
            }
        } else {
            let retry_msg = build_retry_prompt(
                last_reason.as_deref().unwrap_or(""),
                &verify_failure_tail,
            );
            if session_id.is_some() {
                ("resume", retry_msg)
            } else {
                ("run", format!("{initial_prompt}\n\n[续接原因]\n{retry_msg}"))
            }
        };

        let policy = match &resolved_policy {
            Ok(p) => p.clone(),
            Err(policy_error) => {
                final_status = "failed".to_string();
                final_reason = "config_error".to_string();
                error_message = Some(policy_error.clone());
                append_pane_log(
                    &paths.pane_log,
                    &format!("attempt {attempt} classified: config_error (policy: {policy_error})"),
                );
                break;
            }
        };

        let built = build_subcli_argv(
            &meta.cli,
            &crate::adapters::BuildArgvOpts {
                role: meta.role.as_str().to_string(),
                mode: mode.to_string(),
                session_id: if mode == "resume" {
                    session_id.clone()
                } else {
                    None
                },
                model: Some(meta.model.clone()),
                effort: Some(meta.effort.clone()),
                session_dir: Some(paths.session_dir.to_string_lossy().into_owned()),
                role_prompt_file: Some(role_prompt_file.clone()),
                role_prompt_dir: roles_dir.clone(),
                install_root: install_root_path.clone(),
                prompt,
                job_id: Some(meta.job.clone()),
                project_root: Some(root_abs.to_string_lossy().into_owned()),
                cargo_target_dir: if meta.role == SubcliRole::Write {
                    caller_cargo_target_dir.clone()
                } else {
                    None
                },
                worktree_port: opt_value(&meta.worktree_port)
                    .and_then(|p| u16::try_from(*p).ok())
                    .filter(|p| *p > 0),
                base_env: env.clone(),
                extra_env: worktree_extra_env.clone(),
                policy: Some(policy),
                ..Default::default()
            },
        )?;
        let bin = resolve_bin_override(env, &meta.cli, &built.bin);
        append_pane_log(
            &paths.pane_log,
            &format!(
                "attempt {attempt}/{max_attempts} start (mode={mode}, bin={bin}, cwd={})",
                exec_cwd.display()
            ),
        );
        let outcome = spawn_attempt(&AttemptParams {
            bin,
            argv: built.argv,
            cwd: exec_cwd.clone(),
            env: built.env,
            events_path: paths.events_file(attempt),
            stderr_path: paths.stderr_file(attempt),
            pane_log: paths.pane_log.clone(),
            cli: meta.cli.clone(),
            timeout_ms,
            stall_ms,
            kill_grace_ms,
            job_dir: paths.dir.clone(),
        });

        redact_observed_session_files(&paths.session_dir);
        redact_text_file_in_place(&paths.events_file(attempt));
        redact_text_file_in_place(&paths.stderr_file(attempt));

        let post_cancel = read_job_meta(&paths.dir).ok().flatten();
        if outcome.cancelled
            || pane_signal_received()
            || post_cancel.as_ref().map(|m| m.status.as_str()) == Some("cancelled")
        {
            final_status = "cancelled".to_string();
            final_reason = "cancelled".to_string();
            break;
        }

        let events_text =
            std::fs::read_to_string(paths.events_file(attempt)).unwrap_or_default();
        let parsed = parse_events_text(&meta.cli, &events_text)?;
        if let Some(sid) = &parsed.session_id {
            session_id = Some(sid.clone());
        }
        if !parsed.final_text.is_empty() {
            final_text = redact_secrets(&parsed.final_text);
            if let Ok(mut shared) = shared_final_text.lock() {
                *shared = final_text.clone();
            }
        }
        if let Some(e) = &parsed.error_message {
            error_message = Some(redact_secrets(e));
        }
        usage = merge_usage(&usage, &parsed.usage);
        let rpc_usage = usage.to_rpc_usage();
        let sid_clone = session_id.clone();
        let err_clone = error_message.clone();
        update_job_meta_locked(&paths.dir, |cur| {
            cur.session_id = Some(sid_clone.clone());
            cur.usage = rpc_usage.clone();
            cur.error_message = Some(err_clone.clone());
        })?;

        // Strict classification order (never the child exit code).
        if outcome.timed_out {
            last_reason = Some("timeout".to_string());
            append_pane_log(&paths.pane_log, &format!("attempt {attempt} classified: timeout"));
        } else if outcome.stalled {
            last_reason = Some("stall".to_string());
            append_pane_log(&paths.pane_log, &format!("attempt {attempt} classified: stall"));
        } else if (!parsed.settled
            && parsed.stop_reason.as_deref() != Some("stop")
            && parsed.stop_reason.as_deref() != Some("error")
            && parsed.stop_reason.as_deref() != Some("length"))
            || parsed.aborted
            || parsed.stop_reason.as_deref() == Some("aborted")
        {
            last_reason = Some("crash".to_string());
            append_pane_log(&paths.pane_log, &format!("attempt {attempt} classified: crash"));
        } else if parsed.stop_reason.as_deref() == Some("error") {
            let err_source = parsed
                .error_message
                .clone()
                .or_else(|| outcome.spawn_error.clone())
                .unwrap_or_default();
            let kind = classify_error(&meta.cli, &err_source);
            append_pane_log(
                &paths.pane_log,
                &format!(
                    "attempt {attempt} classified: error ({})",
                    match kind {
                        ErrorClass::RateLimit => "rate_limit",
                        ErrorClass::Quota => "quota",
                        ErrorClass::Config => "config",
                        ErrorClass::Transient => "transient",
                    }
                ),
            );
            match kind {
                ErrorClass::Quota => {
                    final_status = "quota_exhausted".to_string();
                    final_reason = "quota_exhausted".to_string();
                    break;
                }
                ErrorClass::RateLimit => {
                    if rate_limit_retries < 1 {
                        rate_limit_retries += 1;
                        if attempt >= max_attempts {
                            rate_limit_extra_run = 1;
                        }
                        rate_limit_redispatch = true;
                        last_reason = Some("rate_limit".to_string());
                        append_pane_log(
                            &paths.pane_log,
                            &format!(
                                "rate_limit (429), waiting {rate_limit_wait_ms}ms before re-dispatch ({rate_limit_retries}/1)"
                            ),
                        );
                        if wait_cancellable(&paths.dir, rate_limit_wait_ms) {
                            final_status = "cancelled".to_string();
                            final_reason = "cancelled".to_string();
                            break;
                        }
                        continue;
                    }
                    final_status = "quota_exhausted".to_string();
                    final_reason = "quota_exhausted".to_string();
                    break;
                }
                ErrorClass::Config => {
                    final_status = "failed".to_string();
                    final_reason = "config_error".to_string();
                    break;
                }
                ErrorClass::Transient => {
                    last_reason = Some("api_error".to_string());
                    if attempt < max_attempts {
                        let wait_ms = resolve_retry_wait_ms(env, attempt);
                        append_pane_log(
                            &paths.pane_log,
                            &format!("transient api_error, waiting {wait_ms}ms before retry"),
                        );
                        if wait_cancellable(&paths.dir, wait_ms) {
                            final_status = "cancelled".to_string();
                            final_reason = "cancelled".to_string();
                            break;
                        }
                        continue;
                    }
                }
            }
        } else if parsed.stop_reason.as_deref() == Some("length") {
            last_reason = Some("truncated".to_string());
            append_pane_log(
                &paths.pane_log,
                &format!("attempt {attempt} classified: length (truncated)"),
            );
        } else {
            let needs_ctx = if parsed.stop_reason.as_deref() == Some("stop") {
                detect_needs_context(&parsed.final_text)
            } else {
                None
            };
            if needs_ctx.is_some() {
                append_pane_log(
                    &paths.pane_log,
                    &format!("attempt {attempt} classified: needs_context"),
                );
                final_status = "needs_context".to_string();
                final_reason = "needs_context".to_string();
                break;
            }
            if meta.role == SubcliRole::Write && !parsed_task.verify.is_empty() {
                let verify_env = build_subcli_env(
                    &meta.cli,
                    &crate::adapters::BuildEnvOpts {
                        role: meta.role.as_str().to_string(),
                        base_env: env.clone(),
                        extra_env: worktree_extra_env.clone(),
                        job_id: Some(meta.job.clone()),
                        project_root: Some(root_abs.to_string_lossy().into_owned()),
                        cargo_target_dir: if meta.role == SubcliRole::Write {
                            caller_cargo_target_dir.clone()
                        } else {
                            None
                        },
                        worktree_port: opt_value(&meta.worktree_port)
                            .and_then(|p| u16::try_from(*p).ok())
                            .filter(|p| *p > 0),
                        ..Default::default()
                    },
                );
                let vres = run_verify_suite(
                    &parsed_task.verify,
                    attempt,
                    &exec_cwd,
                    &verify_env,
                    &paths.verify_log,
                    verify_timeout_ms,
                    kill_grace_ms,
                )?;
                verify_results = vres.results;
                redact_text_file_in_place(&paths.verify_log);
                if vres.all_passed {
                    append_pane_log(&paths.pane_log, &format!("attempt {attempt} verify passed"));
                    final_status = "done".to_string();
                    final_reason = "ok".to_string();
                    break;
                }
                last_reason = Some("verify_failed".to_string());
                verify_failure_tail = vres.failure_tail;
                append_pane_log(&paths.pane_log, &format!("attempt {attempt} verify failed"));
            } else {
                final_status = "done".to_string();
                final_reason = "ok".to_string();
                break;
            }
        }
        if attempt >= max_attempts {
            final_status = "failed".to_string();
            final_reason = last_reason.clone().unwrap_or_else(|| "failed".to_string());
            break;
        }
    }

    if final_status == "cancelled" {
        let ended_at = now_iso();
        let finished = update_job_meta_locked(&paths.dir, |cur| {
            cur.status = "cancelled".to_string();
            cur.reason = Some(Some("cancelled".to_string()));
            cur.runner_pid = Some(None);
            cur.child_pid = Some(None);
            if opt_str(&cur.ended_at).is_none() {
                cur.ended_at = Some(Some(ended_at.clone()));
            }
            cur.notify = "none".to_string();
            cur.mail_id = Some(None);
        })?;
        return Ok(finished);
    }

    let mut wt = finalize_write_worktree(&meta);
    if !wt.commit_ok {
        let warn = format!(
            "worktree 提交失败（现场 worktree 与分支已完整保留，严禁删除）：{}",
            wt.commit_error.clone().unwrap_or_else(|| "commit_failed".to_string())
        );
        append_pane_log(&paths.pane_log, &format!("ERROR: {warn}"));
        final_status = "failed".to_string();
        final_reason = "commit_failed".to_string();
        error_message = Some(match &error_message {
            Some(e) => format!("{e}；{warn}"),
            None => warn,
        });
        wt.commit_error = None;
    }
    let verify_log_text = std::fs::read_to_string(&paths.verify_log).unwrap_or_default();
    let ended_at = now_iso();

    let mut preview = meta.clone();
    preview.status = final_status.clone();
    preview.reason = Some(Some(final_reason.clone()));
    preview.attempts = attempts;
    preview.max_attempts = max_attempts;
    preview.session_id = Some(session_id.clone());
    preview.ended_at = Some(Some(ended_at.clone()));
    preview.usage = usage.to_rpc_usage();
    preview.error_message = Some(error_message.clone());
    preview.verify_results = verify_results.clone();
    apply_wt_info(&mut preview, &wt);
    let (_result_text, card_text) = write_job_outputs(
        paths,
        &preview,
        &final_text,
        &verify_log_text,
        root_abs,
        DEFAULT_SUBCLI_SCRIPT_PATH,
    )?;

    let (notify, mail_id) =
        deliver_notification(root_abs, &preview, &card_text, paths, notifier.as_ref());
    let finished = update_job_meta_locked(&paths.dir, |cur| {
        if cur.status == "cancelled" {
            cur.runner_pid = Some(None);
            cur.child_pid = Some(None);
            if opt_str(&cur.ended_at).is_none() {
                cur.ended_at = Some(Some(ended_at.clone()));
            }
            cur.notify = "none".to_string();
            cur.mail_id = Some(None);
            return;
        }
        cur.status = final_status.clone();
        cur.reason = Some(Some(final_reason.clone()));
        cur.attempts = attempts;
        cur.max_attempts = max_attempts;
        cur.session_id = Some(session_id.clone());
        cur.ended_at = Some(Some(ended_at.clone()));
        cur.usage = usage.to_rpc_usage();
        cur.error_message = Some(error_message.clone());
        cur.verify_results = verify_results.clone();
        cur.resume_message = Some(None);
        cur.runner_pid = Some(None);
        cur.child_pid = Some(None);
        cur.notify = notify.clone();
        cur.mail_id = Some(mail_id.clone());
        apply_wt_info(cur, &wt);
    })?;
    append_pane_log(
        &paths.pane_log,
        &format!(
            "job finished: status={}, reason={}, notify={}",
            finished.status,
            opt_str(&finished.reason).unwrap_or(""),
            finished.notify
        ),
    );
    Ok(finished)
}

/// Cancels one job (legacy `handleCancel` core): stamps
/// `cancelled` under the lock first (the runner can never deliver
/// afterwards), kills child/runner process groups and the pane,
/// then clears pids. Idempotent for already-cancelled jobs.
pub fn cancel_job(
    project_root: &Path,
    job_id: &str,
    caller: Option<&VerifiedCaller>,
    roster: &Roster,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> SubcliResult<SubcliCancelResult> {
    let caller = crate::jobs::require_verified_caller(caller)?;
    crate::jobs::assert_entry_allowed("cancel", caller)?;
    crate::jobs::assert_caller_resolved(caller)?;
    if !crate::jobs::is_valid_job_id(job_id) {
        return Err(SubcliError::new(
            crate::error::codes::STATE_INVALID,
            "用法：subcli cancel <job>",
            4,
        ));
    }
    let paths = job_paths(project_root, job_id);
    let meta = read_job_meta(&paths.dir)?.ok_or_else(|| {
        SubcliError::not_found_cli(format!("未找到任务 {job_id}"))
    })?;
    crate::jobs::assert_can_manage_job(caller, roster, &meta)?;
    if is_native_copy_job(&meta) {
        return Err(SubcliError::new(
            crate::error::codes::STATE_INVALID,
            format!("任务 {job_id} 为副本任务，请用 discard"),
            4,
        ));
    }
    let runner_alive = opt_value(&meta.runner_pid).is_some_and(|p| pid_alive(*p));
    let probe = crate::backends::probe_meta(project_root, &meta, env, tmux_socket, hc_bin);
    let pane_alive = probe.alive;
    if meta.status == "cancelled" && !runner_alive && !pane_alive {
        return Ok(SubcliCancelResult {
            ok: true,
            job: job_id.to_string(),
            status: Some("cancelled".to_string()),
            cancelled_at: opt_str(&meta.cancelled_at).map(str::to_string),
            message: Some(format!("cancelled {job_id}")),
            extra: Default::default(),
        });
    }
    if crate::jobs::is_terminal_status(&meta.status) && !runner_alive && !pane_alive {
        return Err(SubcliError::new(
            crate::error::codes::STATE_INVALID,
            format!("任务 {job_id} 已终态（{}），无法取消", meta.status),
            4,
        ));
    }
    let snapshot = with_job_lock(
        &paths.dir,
        Duration::from_secs(15),
        Duration::from_secs(5),
        || {
            let cur = read_job_meta(&paths.dir)?.ok_or_else(|| {
                SubcliError::not_found_cli(format!("任务元信息不存在: {}", paths.meta.display()))
            })?;
            let cancelled_at = opt_str(&cur.cancelled_at)
                .map(str::to_string)
                .unwrap_or_else(now_iso);
            let mut next = cur.clone();
            next.status = "cancelled".to_string();
            next.reason = Some(Some("cancelled".to_string()));
            next.cancelled_at = Some(Some(cancelled_at));
            next.notify = "none".to_string();
            next.mail_id = Some(None);
            crate::jobs::write_job_meta(&paths.dir, &next)?;
            Ok(cur)
        },
    )?;
    if let Some(pid) = opt_value(&snapshot.child_pid).copied()
        && pid_alive(pid) {
            kill_process_group(pid, 500);
        }
    if let Some(pid) = opt_value(&snapshot.runner_pid).copied()
        && pid_alive(pid) {
            kill_process_group(pid, 500);
        }
    if let Some(pid) = probe.pane_pid
        && Some(pid) != opt_value(&snapshot.runner_pid).copied() && pid_alive(pid) {
            kill_process_group(pid, 500);
        }
    crate::backends::kill_pane_for_meta(project_root, &snapshot, env, tmux_socket, hc_bin);

    let finished = update_job_meta_locked(&paths.dir, |cur| {
        cur.status = "cancelled".to_string();
        cur.reason = Some(Some("cancelled".to_string()));
        cur.runner_pid = Some(None);
        cur.child_pid = Some(None);
        if opt_str(&cur.ended_at).is_none() {
            cur.ended_at = Some(Some(now_iso()));
        }
        cur.notify = "none".to_string();
        cur.mail_id = Some(None);
    })?;
    Ok(SubcliCancelResult {
        ok: true,
        job: job_id.to_string(),
        status: Some("cancelled".to_string()),
        cancelled_at: opt_str(&finished.cancelled_at).map(str::to_string),
        message: Some(format!("cancelled {job_id}")),
        extra: Default::default(),
    })
}

/// Reaps orphaned running / stale-pending jobs (legacy
/// `reapSubcliJobs`): a job whose runner pid and backend pane are
/// both dead is settled as `failed` with reason `runner_died`
/// (exactly the legacy reason string).
/// A per-job failure (including worktree finalization) is
/// recorded in `errors` and never aborts the whole reap round.
pub fn reap_jobs(
    project_root: &Path,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
    now_ms_value: i64,
) -> SubcliResult<SubcliReapResult> {
    reap_jobs_with_notifier(project_root, env, tmux_socket, hc_bin, now_ms_value, None)
}

/// [`reap_jobs`] with an injected completion-mail notifier.
pub fn reap_jobs_with_notifier(
    project_root: &Path,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
    now_ms_value: i64,
    notifier: Option<Arc<dyn MailNotifier>>,
) -> SubcliResult<SubcliReapResult> {
    let metas = crate::jobs::list_all_job_metas(project_root);
    let mut reaped: Vec<SubcliReapedItem> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for record in &metas {
        let m = &record.meta;
        let is_stale_pending = m.status == "pending"
            && crate::jobs::parse_timestamp_ms(&m.created_at)
                .map(|created| now_ms_value - created >= 15_000)
                .unwrap_or(false);
        if m.status != "running" && !is_stale_pending {
            continue;
        }
        let probe =
            crate::backends::probe_meta(project_root, m, env, tmux_socket, hc_bin);
        let pid_is_alive =
            opt_value(&m.runner_pid).is_some_and(|pid| pid_alive(*pid));
        if probe.alive || pid_is_alive {
            continue;
        }
        let paths = job_paths(project_root, &m.job);
        let outcome = with_job_lock(
            &paths.dir,
            Duration::from_secs(15),
            Duration::from_secs(5),
            || {
                let Some(cur) = read_job_meta(&paths.dir)? else {
                    return Ok(None);
                };
                let cur_stale_pending = cur.status == "pending"
                    && crate::jobs::parse_timestamp_ms(&cur.created_at)
                        .map(|created| now_ms_value - created >= 15_000)
                        .unwrap_or(false);
                if cur.status != "running" && !cur_stale_pending {
                    return Ok(None);
                }
                if crate::backends::is_backend_job_alive(
                    project_root,
                    &cur,
                    env,
                    tmux_socket,
                    hc_bin,
                ) {
                    return Ok(None);
                }
                if opt_value(&cur.runner_pid).is_some_and(|pid| pid_alive(*pid)) {
                    return Ok(None);
                }
                // Legacy: finalize failures are caught per job
                // (wtInfo = {} fallback) and never abort the reap.
                let wt = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    finalize_write_worktree(&cur)
                })) {
                    Ok(wt) => wt,
                    Err(_) => WtInfo {
                        diff_stat: cur.diff_stat.clone(),
                        changed_files: cur.changed_files.clone(),
                        out_of_scope_files: cur.out_of_scope_files.clone(),
                        commit_ok: true,
                        commit_error: None,
                    },
                };
                let mut note = String::new();
                let mut wt_info = wt;
                if !wt_info.commit_ok {
                    note = format!(
                        "；worktree 提交失败（现场已保留）：{}",
                        wt_info
                            .commit_error
                            .clone()
                            .unwrap_or_else(|| "commit_failed".to_string())
                    );
                    wt_info.commit_error = None;
                }
                let verify_log_text =
                    std::fs::read_to_string(&paths.verify_log).unwrap_or_default();
                let ended_at = crate::jobs::iso_from_ms(now_ms_value);
                let base_msg = opt_str(&cur.error_message)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("runner 进程已退出且状态未结算");
                let error_message = redact_secrets(&format!("{base_msg}{note}"));
                let mut next_meta = cur.clone();
                next_meta.status = "failed".to_string();
                next_meta.reason = Some(Some("runner_died".to_string()));
                next_meta.runner_pid = Some(None);
                next_meta.child_pid = Some(None);
                next_meta.ended_at = Some(Some(ended_at.clone()));
                next_meta.error_message = Some(Some(error_message.clone()));
                apply_wt_info(&mut next_meta, &wt_info);
                redact_observed_session_files(&paths.session_dir);
                let (_result, card_text) = write_job_outputs(
                    &paths,
                    &next_meta,
                    "",
                    &verify_log_text,
                    project_root,
                    DEFAULT_SUBCLI_SCRIPT_PATH,
                )?;
                let (notify, mail_id) = deliver_notification(
                    project_root,
                    &next_meta,
                    &card_text,
                    &paths,
                    notifier.as_ref(),
                );
                next_meta.notify = notify;
                next_meta.mail_id = Some(mail_id.clone());
                crate::jobs::write_job_meta(&paths.dir, &next_meta)?;
                Ok(Some(SubcliReapedItem {
                    job: next_meta.job.clone(),
                    subcli: next_meta.subcli.clone(),
                    parent_name: next_meta.parent_name.clone(),
                    reason: "runner_died".to_string(),
                    notify: next_meta.notify.clone(),
                    mail_id: Some(mail_id),
                    extra: Default::default(),
                }))
            },
        );
        // One job's failure is recorded and the round continues
        // with the next job (never aborts the whole reap).
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                errors.push(format!("reap {}: {}", m.job, err.message));
                continue;
            }
        };
        if let Some(item) = outcome {
            reaped.push(item);
        }
    }
    Ok(SubcliReapResult {
        ok: Some(true),
        reaped,
        deleted_jobs: Vec::new(),
        protected_jobs: Vec::new(),
        skipped_fresh_jobs: Vec::new(),
        pruned_worktrees: Vec::new(),
        errors: errors.into_iter().map(Value::String).collect(),
        extra: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_pid_dead(pid: i64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !pid_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        !pid_alive(pid)
    }

    #[test]
    fn c1758_read_skips_verify_write_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("repo");
        let wt = root.join("work/subcli/worktrees/wt");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(wt.join(".git")).unwrap();
        let roles = root.join("install/scripts/subcli/roles");
        std::fs::create_dir_all(&roles).unwrap();
        for (n, c) in [("read.md", "rp"), ("write.md", "wp")] {
            std::fs::write(roles.join(n), c).unwrap();
        }
        let policy = root.join("policy.toml");
        std::fs::write(&policy, "schema_version = 1\n[defaults]\nallowed_read_dirs = [\"repo\"]\nforbidden_dirs = [\"ledger\",\"work\"]\n[profiles.default.read]\nnetwork = false\nallow_task_network_override = true\n[profiles.default.write]\nnetwork = false\nallow_task_network_override = false\nwrite_scope = \"worktree\"\n").unwrap();
        let fake = root.join("fake.sh");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' '{\"timestamp\":1,\"type\":\"step_start\",\"sessionID\":\"s\",\"part\":{\"id\":\"p\"}}' '{\"timestamp\":2,\"type\":\"text\",\"sessionID\":\"s\",\"part\":{\"messageID\":\"m\",\"text\":\"ok\"}}' '{\"timestamp\":3,\"type\":\"step_finish\",\"sessionID\":\"s\",\"part\":{\"reason\":\"stop\",\"cost\":0,\"tokens\":{\"input\":1,\"output\":1,\"cache\":{\"read\":0,\"write\":0},\"reasoning\":0}}}'\n").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = BTreeMap::new();
        for k in ["PATH", "HOME", "USER", "LOGNAME", "LANG", "TERM"] {
            if let Ok(v) = std::env::var(k) { env.insert(k.to_string(), v); }
        }
        for (k, v) in [
            ("CODINGHUB_SUBCLI_POLICY_PATH", policy.display().to_string()),
            ("CODINGHUB_INSTALL_ROOT", root.join("install").display().to_string()),
            ("CODINGHUB_SUBCLI_BIN_OPENCODE", fake.display().to_string()),
            ("CODINGHUB_SUBCLI_RETRY_WAIT_MS", "10".into()),
            ("CODINGHUB_SUBCLI_TIMEOUT_MS", "20000".into()),
            ("CODINGHUB_SUBCLI_STALL_MS", "20000".into()),
            ("CODINGHUB_SUBCLI_VERIFY_TIMEOUT_MS", "20000".into()),
            ("CODINGHUB_SUBCLI_KILL_GRACE_MS", "500".into()),
        ] { env.insert(k.to_string(), v); }
        let run = |job: &str, role: SubcliRole, marker: &Path| {
            let tid = if role == SubcliRole::Write { "write" } else { "read" };
            let mut meta = SubcliJobMeta {
                job: job.to_string(), subcli: "s".into(), parent_name: "p".into(),
                cli: "opencode".into(), model: "m".into(), role: role.clone(),
                title: job.to_string(), status: "pending".into(), cwd: "repo".into(),
                ..Default::default()
            };
            if role == SubcliRole::Write {
                meta.worktree = Some(Some(wt.display().to_string()));
            }
            let task = format!("---\ntitle: t\nrole: {tid}\nverify:\n  - touch {}\n---\n\nbody\n", marker.display());
            crate::jobs::init_job_directory(root, &meta, &task).unwrap();
            run_pane_with_env(root, job, &env).unwrap()
        };
        let rm = root.join("read.marker");
        let read_done = run("subR-20261226-120000-ab12", SubcliRole::Read, &rm);
        assert!(!rm.exists(), "read role must not run verify: {read_done:?}");
        assert!(read_done.verify_results.is_empty());
        let wm = root.join("write.marker");
        let write_done = run("subW-20261226-120000-ab12", SubcliRole::Write, &wm);
        assert!(wm.exists(), "write role must run verify: {write_done:?}");
        assert_eq!(write_done.verify_results.len(), 1);
    }

    #[test]
    fn kill_process_group_escalates_to_sigkill() {
        // Child ignores SIGTERM: kill_process_group must still
        // deliver SIGKILL at the grace deadline (no orphans).
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; sleep 30"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh");
        let pid = child.id() as i64;
        let started = Instant::now();
        kill_process_group(pid, 300);
        assert!(
            wait_pid_dead(pid, Duration::from_secs(3)),
            "TERM-ignoring child survived kill_process_group"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = child.wait();
    }

    #[test]
    fn pane_signal_handler_terms_active_child_group() {
        install_pane_signal_handlers(200);
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh");
        let pid = child.id() as i64;
        set_active_child_pid(pid);
        // SAFETY: raise() delivers SIGTERM to this test process;
        // the pane handler must TERM the active child group.
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        assert!(pane_signal_received());
        assert!(
            wait_pid_dead(pid, Duration::from_secs(3)),
            "active child group was not SIGTERMed by the handler"
        );
        let _ = child.wait();
        set_active_child_pid(0);
        SIGNAL_RECEIVED.store(false, Ordering::SeqCst);
        // Restore default disposition for the rest of the suite.
        // SAFETY: SIG_DFL as sighandler is the libc default.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }
}
