//! Standalone health probe (`codinghub health-probe`), a pure-std port of
//! `scripts/health-probe.mjs`: HTTP GET via `TcpStream`, threshold-5
//! first-crossing restart judgement, 8-column tab-separated rotating log,
//! and exit 0 even when the probe itself fails.

use crate::util;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default probe port.
pub const DEFAULT_PORT: &str = "7320";
/// Default per-probe timeout in ms.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Default consecutive-failure threshold.
pub const DEFAULT_FAILURE_THRESHOLD: i64 = 5;
/// Default log rotation threshold (1 MiB).
pub const DEFAULT_LOG_MAX_BYTES: u64 = 1024 * 1024;
/// Default restart-command timeout in ms.
pub const DEFAULT_RESTART_TIMEOUT_MS: u64 = 15_000;

/// Fully-resolved probe configuration (env + overrides applied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeConfig {
    pub url: String,
    pub timeout_ms: u64,
    pub state_file: PathBuf,
    pub log_file: PathBuf,
    pub config_file: PathBuf,
    pub max_bytes: u64,
    pub failure_threshold: i64,
    pub restart_timeout_ms: u64,
    pub systemctl_bin: String,
    pub auto_restart: Option<bool>,
}

/// Outcome of one probe run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub reason: String,
    pub status_code: Option<u32>,
    pub consecutive_failures: i64,
    pub prior_failures: i64,
    pub stuck: bool,
    pub was_stuck: bool,
    pub restart: String,
    pub recovered: bool,
    pub note: String,
    pub line: String,
    pub url: String,
    pub state_file: PathBuf,
    pub log_file: PathBuf,
}

fn read_positive_int(raw: Option<&str>, fallback: u64) -> u64 {
    let Some(text) = raw else { return fallback };
    match text.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n > 0.0 => n.trunc() as u64,
        _ => fallback,
    }
}

fn sanitize_field(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        let c = match ch {
            '\t' | '\r' | '\n' => ' ',
            '|' => '｜',
            other => other,
        };
        out.push(c);
    }
    out.trim().chars().take(max_chars).collect()
}

fn read_auto_restart(config_file: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(config_file) else { return true };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return true };
    value.get("autoRestart").and_then(Value::as_bool).unwrap_or(true)
}

/// Resolves probe configuration from the environment.
pub fn config_from_env(env: &HashMap<String, String>) -> ProbeConfig {
    let home = util::home_dir(env);
    let port = util::env_nonempty(env, "INITIALIZER_PORT")
        .or_else(|| util::env_nonempty(env, "PORTAL_PORT"))
        .unwrap_or(DEFAULT_PORT)
        .to_string();
    let url = util::env_nonempty(env, "CODINGHUB_HEALTH_PROBE_URL")
        .map(str::to_string)
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}/_portal/health"));
    // Preserve explicit empty string overrides (`??` semantics in JS, `C1414` #2/#14):
    // e.g. `CODINGHUB_HEALTH_PROBE_SYSTEMCTL_BIN=""` must NOT fall back to real `systemctl`.
    let state_file = match env.get("CODINGHUB_HEALTH_PROBE_STATE_FILE") {
        Some(v) => util::expand_home(v, &home),
        None => home.join(".local/state/codinghub/health-probe.json"),
    };
    let log_file = match env.get("CODINGHUB_HEALTH_PROBE_LOG_FILE") {
        Some(v) => util::expand_home(v, &home),
        None => home.join(".local/state/codinghub/health-probe.log"),
    };
    let config_file = match env.get("CODINGHUB_HEALTH_PROBE_CONFIG_FILE") {
        Some(v) => util::expand_home(v, &home),
        None => home.join(".config/codinghub/health-probe.json"),
    };
    let systemctl_bin = match env.get("CODINGHUB_HEALTH_PROBE_SYSTEMCTL_BIN") {
        Some(v) => v.clone(),
        None => "systemctl".to_string(),
    };
    ProbeConfig {
        url,
        timeout_ms: read_positive_int(util::env_nonempty(env, "CODINGHUB_HEALTH_PROBE_TIMEOUT_MS"), DEFAULT_TIMEOUT_MS),
        state_file,
        log_file,
        config_file,
        max_bytes: read_positive_int(util::env_nonempty(env, "CODINGHUB_HEALTH_PROBE_LOG_MAX_BYTES"), DEFAULT_LOG_MAX_BYTES),
        failure_threshold: DEFAULT_FAILURE_THRESHOLD,
        restart_timeout_ms: read_positive_int(util::env_nonempty(env, "CODINGHUB_HEALTH_PROBE_RESTART_TIMEOUT_MS"), DEFAULT_RESTART_TIMEOUT_MS),
        systemctl_bin,
        auto_restart: None,
    }
}

#[derive(Debug, Clone)]
struct PersistedState {
    consecutive_failures: i64,
    was_stuck: bool,
    last_restart_at: Option<String>,
    last_restart_ok: Option<bool>,
}

fn read_state(state_file: &Path) -> PersistedState {
    let fallback = || PersistedState { consecutive_failures: 0, was_stuck: false, last_restart_at: None, last_restart_ok: None };
    let Ok(text) = std::fs::read_to_string(state_file) else { return fallback() };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return fallback() };
    if !value.is_object() {
        return fallback();
    }
    let failures = value.get("consecutiveFailures").and_then(Value::as_i64).filter(|n| *n >= 0).unwrap_or(0);
    PersistedState {
        consecutive_failures: failures,
        was_stuck: value.get("wasStuck").and_then(Value::as_bool).unwrap_or(false),
        last_restart_at: value.get("lastRestartAt").and_then(Value::as_str).map(str::to_string),
        last_restart_ok: value.get("lastRestartOk").and_then(Value::as_bool),
    }
}

fn write_state_atomic(state_file: &Path, state: &Value) -> Result<(), String> {
    if let Some(parent) = state_file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!("{}.{}.{}.tmp", state_file.display(), std::process::id(), util::now_ms()));
    let body = format!("{}\n", serde_json::to_string_pretty(state).map_err(|e| e.to_string())?);
    let result = std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, state_file));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(result.err().map(|e| e.to_string()).unwrap_or_else(|| "write state failed".to_string()));
    }
    Ok(())
}

fn append_log(log_file: &Path, line: &str, max_bytes: u64) -> Result<(), String> {
    if let Some(parent) = log_file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    match std::fs::metadata(log_file) {
        Ok(meta) => {
            if meta.len() > max_bytes {
                let rotated = PathBuf::from(format!("{}.1", log_file.display()));
                std::fs::rename(log_file, &rotated).map_err(|e| e.to_string())?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let mut file = std::fs::OpenOptions::new().append(true).create(true).open(log_file).map_err(|e| e.to_string())?;
    writeln!(file, "{line}").map_err(|e| e.to_string())
}

struct HttpOutcome {
    ok: bool,
    reason: String,
    status_code: Option<u32>,
    latency_ms: u64,
}

fn parse_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(pos) => (&rest[..pos], rest[pos..].to_string()),
        None => (rest, "/".to_string()),
    };
    // Strip optional userinfo: everything up to the LAST '@' belongs to
    // the userinfo (which may itself contain ':' and '@'), so neither
    // separator can be confused with the host/port split below (C1414 #14).
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    // Bracketed IPv6 literal: the host runs to the matching ']', and only
    // an optional `:port` may follow it. The returned host is the bare
    // literal (no brackets) suitable for `to_socket_addrs`; the caller
    // re-brackets it for the `Host:` header.
    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = after_open[..close].to_string();
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            80
        } else {
            tail.strip_prefix(':')?.parse::<u16>().ok()?
        };
        (host, port)
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
            None => (host_port.to_string(), 80),
        }
    };
    let host = if host.is_empty() { "127.0.0.1".to_string() } else { host };
    Some((host, port, if path.is_empty() { "/".to_string() } else { path }))
}

fn probe_http(url: &str, timeout_ms: u64) -> HttpOutcome {
    let started = Instant::now();
    let finish = |ok: bool, reason: String, status_code: Option<u32>| HttpOutcome {
        ok,
        reason,
        status_code,
        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    let Some((host, port, path)) = parse_url(url) else {
        return finish(false, sanitize_field("invalid_url", 240), None);
    };
    let deadline = started + Duration::from_millis(timeout_ms);
    let addrs: Vec<_> = match (host.as_str(), port).to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(e) => return finish(false, err_reason(&e, timeout_ms), None),
    };
    if addrs.is_empty() {
        return finish(false, "ENOENT".to_string(), None);
    }
    // Try every resolved address so `localhost` resolving `::1` first still
    // connects when the service listens only on IPv4 (`C1414` #14).
    let mut connected: Option<TcpStream> = None;
    let mut last_err: Option<std::io::Error> = None;
    for addr in addrs {
        let now = Instant::now();
        if now >= deadline {
            return finish(false, "timeout".to_string(), None);
        }
        match TcpStream::connect_timeout(&addr, deadline - now) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let Some(mut stream) = connected else {
        let msg = last_err
            .map(|e| err_reason(&e, timeout_ms))
            .unwrap_or_else(|| "ENOENT".to_string());
        return finish(false, msg, None);
    };
    let rem = deadline.saturating_duration_since(Instant::now());
    let _ = stream.set_read_timeout(Some(rem.max(Duration::from_millis(1))));
    let _ = stream.set_write_timeout(Some(rem.max(Duration::from_millis(1))));
    // IPv6 literals need brackets in the Host header (bare `::1:7320` is
    // ambiguous); `parse_url` returns the bare literal.
    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    if let Err(e) = stream.write_all(request.as_bytes()) {
        return finish(false, err_reason(&e, timeout_ms), None);
    }
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut header_end: Option<usize> = None;
    let mut expected_body_len: Option<usize> = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let hdr = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdr.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                            && let Ok(cl) = v.trim().parse::<usize>()
                        {
                            expected_body_len = Some(cl);
                            break;
                        }
                    }
                }
                // Complete as soon as Content-Length bytes arrive (don't wait for EOF).
                if let (Some(end), Some(cl)) = (header_end, expected_body_len)
                    && buf.len() >= end + cl
                {
                    break;
                }
                if buf.len() > 1024 * 1024 {
                    break;
                }
            }
            Err(e) => return finish(false, err_reason(&e, timeout_ms), None),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u32>().ok());
    match status {
        Some(code) if (200..300).contains(&code) => finish(true, "-".to_string(), Some(code)),
        Some(code) => finish(false, format!("http_status_{code}"), Some(code)),
        None => finish(false, "bad_response".to_string(), None),
    }
}

fn err_reason(err: &std::io::Error, _timeout_ms: u64) -> String {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "timeout".to_string(),
        ErrorKind::ConnectionRefused => "ECONNREFUSED".to_string(),
        ErrorKind::NotFound => "ENOENT".to_string(),
        ErrorKind::ConnectionReset => "ECONNRESET".to_string(),
        ErrorKind::PermissionDenied => "EACCES".to_string(),
        _ => sanitize_field(&err.to_string(), 240),
    }
}

fn restart_service(systemctl_bin: &str, timeout_ms: u64) -> (bool, String) {
    if systemctl_bin.trim().is_empty() {
        return (false, "empty_systemctl_bin".to_string());
    }
    let child = Command::new(systemctl_bin)
        .args(["--user", "restart", "codinghub.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (false, sanitize_field(&e.to_string(), 120)),
    };
    // Drain stdout/stderr concurrently so large output never deadlocks the pipe (`C1414` #14).
    let stdout_handle = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut sent_term = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = stdout_handle.and_then(|h| h.join().ok());
                let stderr_bytes = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
                return if status.success() {
                    (true, String::new())
                } else {
                    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
                    let detail = if stderr.trim().is_empty() {
                        format!("exit={}", status.code().map_or_else(|| "?".to_string(), |c| c.to_string()))
                    } else {
                        sanitize_field(&stderr, 120)
                    };
                    (false, detail)
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    if !sent_term {
                        sent_term = true;
                        unsafe {
                            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                        }
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.and_then(|h| h.join().ok());
                    let _ = stderr_handle.and_then(|h| h.join().ok());
                    return (false, "timeout".to_string());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = stdout_handle.and_then(|h| h.join().ok());
                let _ = stderr_handle.and_then(|h| h.join().ok());
                return (false, sanitize_field(&e.to_string(), 120));
            }
        }
    }
}

/// Runs one probe with an already-resolved configuration.
pub fn run_health_probe_with_config(config: &ProbeConfig) -> Result<ProbeResult, String> {
    let auto_restart = config.auto_restart.unwrap_or_else(|| read_auto_restart(&config.config_file));
    let state = read_state(&config.state_file);
    let prior_failures = state.consecutive_failures;
    let probe = probe_http(&config.url, config.timeout_ms);
    let at = util::now_iso();
    let reason = if probe.ok { "-".to_string() } else { sanitize_field(&probe.reason, 240) };
    let mut failures: i64;
    let log_failures: i64;
    let mut was_stuck = state.was_stuck;
    let mut stuck = false;
    let mut restart = "none".to_string();
    let mut note = String::new();
    let mut last_restart_at = state.last_restart_at.clone();
    let mut last_restart_ok = state.last_restart_ok;
    let mut recovered = false;

    if probe.ok {
        failures = 0;
        log_failures = 0;
        if was_stuck {
            recovered = true;
            was_stuck = false;
            note = "恢复（此前判定卡死，连续失败计数清零）".to_string();
        }
    } else {
        failures = prior_failures + 1;
        log_failures = failures;
        let crosses = failures >= config.failure_threshold && prior_failures < config.failure_threshold;
        if crosses {
            stuck = true;
            was_stuck = true;
            if auto_restart {
                let (ok, detail) = restart_service(&config.systemctl_bin, config.restart_timeout_ms);
                restart = if ok { "ok" } else { "fail" }.to_string();
                last_restart_at = Some(at.clone());
                last_restart_ok = Some(ok);
                note = if ok {
                    format!("判定卡死（连续 {failures} 次）→ 已自动重启")
                } else if detail.is_empty() {
                    format!("判定卡死（连续 {failures} 次）→ 重启失败")
                } else {
                    format!("判定卡死（连续 {failures} 次）→ 重启失败（{detail}）")
                };
                failures = 0;
            } else {
                restart = "skipped".to_string();
                note = "判定卡死（autoRestart=false，仅记录）".to_string();
            }
        } else {
            note = format!("连续失败 {failures} 次");
        }
    }

    let state_obj = serde_json::json!({
        "consecutiveFailures": failures,
        "wasStuck": was_stuck,
        "lastAt": at,
        "lastStatus": if probe.ok { "ok" } else { "fail" },
        "lastLatencyMs": probe.latency_ms,
        "lastReason": if probe.ok { Value::Null } else { Value::String(reason.clone()) },
        "lastRestartAt": last_restart_at,
        "lastRestartOk": last_restart_ok,
    });
    write_state_atomic(&config.state_file, &state_obj)?;

    let line = [
        at,
        if probe.ok { "ok" } else { "fail" }.to_string(),
        format!("{}ms", probe.latency_ms),
        reason.clone(),
        format!("fails={log_failures}"),
        format!("stuck={stuck}"),
        format!("restart={restart}"),
        note.clone(),
    ]
    .join("\t");
    append_log(&config.log_file, &line, config.max_bytes)?;

    Ok(ProbeResult {
        ok: probe.ok,
        latency_ms: probe.latency_ms,
        reason,
        status_code: probe.status_code,
        consecutive_failures: failures,
        prior_failures,
        stuck,
        was_stuck,
        restart,
        recovered,
        note,
        line,
        url: config.url.clone(),
        state_file: config.state_file.clone(),
        log_file: config.log_file.clone(),
    })
}

/// Runs one probe from the process environment (the `health-probe` command).
pub fn run_health_probe(env: &HashMap<String, String>) -> Result<ProbeResult, String> {
    run_health_probe_with_config(&config_from_env(env))
}

/// Entry point for the `health-probe` subcommand: prints the log line and
/// always exits 0 unless persisting state/log itself fails (exit 1).
pub fn run_health_probe_cli(env: &HashMap<String, String>) -> i32 {
    match run_health_probe(env) {
        Ok(result) => {
            println!("{}", result.line);
            0
        }
        Err(e) => {
            eprintln!("health-probe error: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn test_config(dir: &Path, url: String) -> ProbeConfig {
        ProbeConfig {
            url,
            timeout_ms: 2_000,
            state_file: dir.join("state.json"),
            log_file: dir.join("probe.log"),
            config_file: dir.join("probe.json"),
            max_bytes: 1024 * 1024,
            failure_threshold: 5,
            restart_timeout_ms: 1_000,
            systemctl_bin: "false".to_string(),
            auto_restart: Some(false),
        }
    }

    fn serve_once(status: u16) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = "{}";
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{port}/_portal/health")
    }

    #[test]
    fn ok_probe_writes_eight_column_line_and_exit_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = serve_once(200);
        let cfg = test_config(dir.path(), url);
        let result = run_health_probe_with_config(&cfg).expect("run");
        assert!(result.ok);
        assert_eq!(result.reason, "-");
        let cols: Vec<&str> = result.line.split('\t').collect();
        assert_eq!(cols.len(), 8, "line: {}", result.line);
        assert_eq!(cols[1], "ok");
        assert!(cols[2].ends_with("ms"));
        assert_eq!(cols[4], "fails=0");
        assert_eq!(cols[5], "stuck=false");
        assert_eq!(cols[6], "restart=none");
        let state: Value = serde_json::from_str(&std::fs::read_to_string(&cfg.state_file).expect("state")).expect("json");
        assert_eq!(state.get("consecutiveFailures").and_then(Value::as_i64), Some(0));
        assert_eq!(state.get("lastStatus").and_then(Value::as_str), Some("ok"));
    }

    #[test]
    fn fifth_failure_crosses_threshold_once_and_rotates_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        // unreachable port: nothing listens on an ephemeral-but-released addr
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let mut cfg = test_config(dir.path(), format!("http://127.0.0.1:{port}/_portal/health"));
        cfg.max_bytes = 16;
        // seed failures=3
        std::fs::write(&cfg.state_file, "{\"consecutiveFailures\":3,\"wasStuck\":false}").expect("seed");
        std::fs::write(&cfg.log_file, "x".repeat(64)).expect("seed log");

        let r4 = run_health_probe_with_config(&cfg).expect("r4");
        assert!(!r4.ok && !r4.stuck);
        assert_eq!(r4.consecutive_failures, 4);
        // first append rotated the oversized log away
        assert!(Path::new(&format!("{}.1", cfg.log_file.display())).exists());

        let r5 = run_health_probe_with_config(&cfg).expect("r5");
        assert!(r5.stuck && r5.was_stuck);
        assert_eq!(r5.restart, "skipped", "autoRestart=false records only");
        assert_eq!(r5.consecutive_failures, 5);
        assert!(r5.line.contains("fails=5"));
        assert!(r5.line.contains("stuck=true"));
        assert!(r5.line.contains("restart=skipped"));

        // sixth failure must not cross again
        let r6 = run_health_probe_with_config(&cfg).expect("r6");
        assert!(!r6.stuck);
        assert_eq!(r6.restart, "none");
        assert_eq!(r6.consecutive_failures, 6);
        assert!(r6.note.contains("连续失败 6 次"));
    }

    #[test]
    fn parse_url_ipv6_brackets_and_userinfo() {
        type UrlCase<'a> = (&'a str, Option<(&'a str, u16, &'a str)>);
        let cases: [UrlCase<'_>; 11] = [
            ("http://[::1]:7320/health", Some(("::1", 7320, "/health"))),
            ("http://[::1]/health", Some(("::1", 80, "/health"))),
            ("http://[2001:db8::1]:8080/x?y=1", Some(("2001:db8::1", 8080, "/x?y=1"))),
            (
                "http://user:pass@127.0.0.1:7320/health",
                Some(("127.0.0.1", 7320, "/health")),
            ),
            (
                "http://user:p@ss@[2001:db8::1]:8080/x",
                Some(("2001:db8::1", 8080, "/x")),
            ),
            ("http://example.com/health", Some(("example.com", 80, "/health"))),
            ("http://example.com", Some(("example.com", 80, "/"))),
            ("http://:7320/x", Some(("127.0.0.1", 7320, "/x"))),
            ("https://127.0.0.1:7320/health", None),
            ("http://[::1/health", None),
            ("http://host:notaport/", None),
        ];
        for (url, expected) in cases {
            let got = parse_url(url);
            let want = expected.map(|(h, p, path)| (h.to_string(), p, path.to_string()));
            assert_eq!(got, want, "parse_url({url:?})");
        }
    }

    #[test]
    fn probe_http_accepts_userinfo_url() {
        // End-to-end: userinfo must not corrupt host/port resolution.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let resp = "HTTP/1.1 200 X\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        let url = format!("http://user:pass@127.0.0.1:{port}/_portal/health");
        let outcome = probe_http(&url, 2_000);
        assert!(outcome.ok, "userinfo URL probe failed: {}", outcome.reason);
        assert_eq!(outcome.status_code, Some(200));
    }
}
