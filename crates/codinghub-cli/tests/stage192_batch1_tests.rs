//! Stage 192 Batch 1 tests: `watch-once`, `claude-stop-hook`, `claude-statusline-render`.

use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_codinghub"))
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let start = Instant::now();
    while !path.exists() && start.elapsed() < timeout {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(path.exists(), "timed out waiting for {}", path.display());
}

fn sorted_keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

#[test]
fn watch_once_matches_legacy_mjs_and_resumes_old_state() {
    let dir = tempfile::tempdir().unwrap();
    let wdir = dir.path().join("watch");
    let sig = wdir.join("signal.log");
    let pid_file = wdir.join("watch.pid");
    let state_file = wdir.join("watch.state.json");
    let ack_file = wdir.join("watch.ack.jsonl");

    // 1) Fixed legacy watch-once.mjs golden artifacts (captured from s192-b2/scripts/mail/channels/assets/watch-once.mjs).
    const LEGACY_STATE: &str = r#"{"pid":2561270,"ppid":2561260,"armedAt":"2026-12-25T06:17:21.959Z","heartbeatAt":"2026-12-25T06:17:21.959Z","cursor":1,"state":"fired"}"#;
    const LEGACY_ACK: &str = r#"{"ts":"2026-12-25T06:17:21.988Z","id":"m1","pid":2561270,"event":"fired"}"#;
    fs::create_dir_all(&wdir).unwrap();
    fs::write(&sig, "NEWMAIL m1 hello\n").unwrap();
    fs::write(&state_file, format!("{LEGACY_STATE}\n")).unwrap();
    fs::write(&ack_file, format!("{LEGACY_ACK}\n")).unwrap();
    let st_js: Value = serde_json::from_str(LEGACY_STATE).unwrap();

    // 2) New Rust `codinghub watch-once` resumes from the exact state file written by Node.
    let child_rs = Command::new(cli_bin())
        .args(["watch-once", "--dir", wdir.to_str().unwrap(), "--poll-ms", "25"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codinghub watch-once");
    wait_for_file(&pid_file, Duration::from_secs(5));
    OpenOptions::new().create(true).append(true).open(&sig).unwrap()
        .write_all(b"ignored-line\nNEWMAIL m2 world\n").unwrap();
    let out_rs = child_rs.wait_with_output().unwrap();
    assert!(out_rs.status.success(), "rs stderr: {}", String::from_utf8_lossy(&out_rs.stderr));
    assert_eq!(String::from_utf8_lossy(&out_rs.stdout).trim(), "NEWMAIL m2 world");
    let st_rs: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(sorted_keys(&st_js), sorted_keys(&st_rs), "state schema mismatch");
    assert_eq!(st_rs["cursor"], 3);
    assert_eq!(st_rs["state"], "fired");
    assert!(!pid_file.exists());

    let acks: Vec<Value> = fs::read_to_string(&ack_file).unwrap()
        .lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(acks.len(), 3);
    assert_eq!(sorted_keys(&acks[0]), sorted_keys(&acks[2]));
    assert_eq!(acks[0]["event"], "fired");
    assert_eq!(acks[0]["id"], "m1");
    assert_eq!(acks[1]["event"], "skipped");
    assert_eq!(acks[2]["event"], "fired");
    assert_eq!(acks[2]["id"], "m2");
}

#[test]
fn watch_once_dedup_timeout_missing_dir_and_sigterm() {
    let miss = Command::new(cli_bin()).arg("watch-once").env_remove("CODINGHUB_WATCH_DIR").output().unwrap();
    assert_eq!(miss.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&miss.stderr).contains("WATCH-ERROR"));

    let dir = tempfile::tempdir().unwrap();
    let wdir = dir.path().join("w2");
    let pid_file = wdir.join("watch.pid");
    let state_file = wdir.join("watch.state.json");

    let mut c1 = Command::new(cli_bin())
        .args(["watch-once", "--dir", wdir.to_str().unwrap(), "--poll-ms", "25"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_for_file(&pid_file, Duration::from_secs(5));

    let dup = Command::new(cli_bin())
        .args(["watch-once", "--dir", wdir.to_str().unwrap(), "--poll-ms", "25"])
        .output().unwrap();
    assert!(dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("WATCH-ALREADY-ARMED"));

    unsafe { libc::kill(c1.id() as libc::pid_t, libc::SIGTERM); }
    let s1 = c1.wait().unwrap();
    assert!(s1.success());
    let st: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(st["state"], "terminated");
    assert!(!pid_file.exists());

    let to = Command::new(cli_bin())
        .args(["watch-once", "--dir", wdir.to_str().unwrap(), "--poll-ms", "20", "--ttl-ms", "60"])
        .output().unwrap();
    assert!(to.status.success());
    let st_to: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(st_to["state"], "timeout");
}

#[test]
fn claude_stop_hook_spool_chain_and_max_chain() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("hook-spool.jsonl");
    let log = dir.path().join("hook.log");
    let counter = dir.path().join("hook-chain-count");
    fs::write(&spool, "{\"id\":\"m-1\",\"text\":\"first msg\"}\nplain second\n").unwrap();

    let run = |stdin_body: &str| {
        let mut child = Command::new(cli_bin())
            .arg("claude-stop-hook")
            .env("CODINGHUB_CLAUDE_HOOK_SPOOL", &spool)
            .env("CODINGHUB_CLAUDE_HOOK_LOG", &log)
            .env("CODINGHUB_CLAUDE_HOOK_COUNTER", &counter)
            .env("CODINGHUB_CLAUDE_HOOK_MAX_CHAIN", "2")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin_body.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };

    let o1 = run(r#"{"hook_event_name":"Stop","stop_hook_active":false}"#);
    assert!(o1.status.success());
    let v1: Value = serde_json::from_slice(&o1.stdout).unwrap();
    assert_eq!(v1["decision"], "block");
    assert_eq!(v1["reason"], "first msg");
    assert_eq!(fs::read_to_string(&counter).unwrap(), "1");

    let o2 = run("{}");
    assert!(o2.status.success());
    let v2: Value = serde_json::from_slice(&o2.stdout).unwrap();
    assert_eq!(v2["decision"], "block");
    assert_eq!(v2["reason"], "plain second");
    assert_eq!(fs::read_to_string(&counter).unwrap(), "2");

    fs::write(&spool, "{\"id\":\"m-3\",\"text\":\"third\"}\n").unwrap();
    let o3 = run("{}");
    assert!(o3.status.success());
    assert!(o3.stdout.is_empty());
    assert_eq!(fs::read_to_string(&counter).unwrap(), "0");
    let logs: Vec<Value> = fs::read_to_string(&log).unwrap()
        .lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(logs.len(), 3);
    assert_eq!(logs[0]["id"], "m-1");
    assert_eq!(logs[2]["action"], "pass");
    assert_eq!(logs[2]["reason"], "max_chain");
}

#[test]
fn claude_statusline_render_default_config_and_preserve_on_empty() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let xdg = dir.path().join("xdg");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg).unwrap();

    // Default config: zero path env vars, only HOME and XDG_RUNTIME_DIR.
    let mut c1 = Command::new(cli_bin())
        .arg("claude-statusline-render")
        .env_clear()
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &xdg)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap();
    c1.stdin.take().unwrap()
        .write_all(br#"{"rate_limits":{"five_hour":{"used_percentage":22.4,"resets_at":1700000000},"seven_day":{"used_percentage":17.2}}}"#)
        .unwrap();
    let o1 = c1.wait_with_output().unwrap();
    assert!(o1.status.success());
    assert_eq!(String::from_utf8_lossy(&o1.stdout), "5h 22% · 7d 17%\n");
    let out_file = home.join(".claude/codinghub-rate-limits.json");
    assert!(out_file.is_file());
    assert_eq!(fs::metadata(&out_file).unwrap().permissions().mode() & 0o777, 0o600);
    let saved: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(saved["rate_limits"]["five_hour"]["used_percentage"], 22.4);
    assert_eq!(saved["rate_limits"]["seven_day"]["used_percentage"], 17.2);

    // Explicit --dir with payload missing rate_limits must preserve existing file.
    let prev = fs::read_to_string(&out_file).unwrap();
    let mut c2 = Command::new(cli_bin())
        .args(["claude-statusline-render", "--dir", home.join(".claude").to_str().unwrap()])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap();
    c2.stdin.take().unwrap().write_all(br#"{"model":"opus"}"#).unwrap();
    let o2 = c2.wait_with_output().unwrap();
    assert!(o2.status.success());
    assert_eq!(String::from_utf8_lossy(&o2.stdout), "\n");
    assert_eq!(fs::read_to_string(&out_file).unwrap(), prev);
}

#[test]
fn watch_once_and_claude_stop_hook_tolerate_invalid_utf8_bytes() {
    // 1) watch-once: invalid UTF-8 byte on line 1 must not block NEWMAIL on line 2.
    let wdir = tempfile::tempdir().unwrap();
    let sig = wdir.path().join("signal.log");
    let mut raw = Vec::new();
    raw.extend_from_slice(b"corrupt-\xFF\xFE-half-char\n");
    raw.extend_from_slice(b"NEWMAIL msg-utf8-ok\n");
    fs::write(&sig, &raw).unwrap();
    let out = Command::new(cli_bin())
        .args(["watch-once", "--dir", wdir.path().to_str().unwrap(), "--ttl-ms", "1500"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("NEWMAIL msg-utf8-ok"), "stdout={stdout}");

    // 2) claude-stop-hook: invalid UTF-8 byte on line 1 of spool must not break line 2 delivery.
    let hdir = tempfile::tempdir().unwrap();
    let spool = hdir.path().join("spool.jsonl");
    let log = hdir.path().join("hook.log");
    let counter = hdir.path().join("counter");
    let mut sraw = Vec::new();
    sraw.extend_from_slice(b"bad-\xE4\xB8-truncated\n");
    sraw.extend_from_slice(br#"{"id":"m-utf8-ok","text":"normal mail"}"#);
    sraw.push(b'\n');
    fs::write(&spool, &sraw).unwrap();

    let run_hook = || {
        let mut c = Command::new(cli_bin())
            .arg("claude-stop-hook")
            .env("CODINGHUB_CLAUDE_HOOK_SPOOL", &spool)
            .env("CODINGHUB_CLAUDE_HOOK_LOG", &log)
            .env("CODINGHUB_CLAUDE_HOOK_COUNTER", &counter)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        c.stdin.take().unwrap().write_all(b"{}").unwrap();
        c.wait_with_output().unwrap()
    };
    let r1 = run_hook();
    assert!(r1.status.success());
    let v1: Value = serde_json::from_slice(&r1.stdout).unwrap();
    assert_eq!(v1["decision"], "block");
    assert!(v1["reason"].as_str().unwrap().contains('\u{FFFD}'));

    let r2 = run_hook();
    assert!(r2.status.success());
    let v2: Value = serde_json::from_slice(&r2.stdout).unwrap();
    assert_eq!(v2["decision"], "block");
    assert_eq!(v2["reason"], "normal mail");
}
