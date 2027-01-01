//! Integration tests for the `codinghub` multi-call binary: a lightweight
//! fake-core UDS NDJSON server plus offline-command coverage. The real
//! binary is driven as a subprocess with a fully isolated environment
//! (`CODINGHUB_TEST=1` + explicit temp socket + temp HOME/XDG dirs).

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_codinghub"))
}

/// Reply the fake core should send for one request.
#[derive(Clone)]
enum FakeReply {
    Ok(Value),
    Err(Value),
}

struct FakeCore {
    sock: PathBuf,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeCore {
    fn start<F>(sock: PathBuf, handler: F) -> Self
    where
        F: Fn(&Value) -> FakeReply + Send + 'static,
    {
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let listener = UnixListener::bind(&sock).expect("bind fake core socket");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim()) else { continue };
                recorded.lock().expect("lock").push(request.clone());
                let reply = handler(&request);
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let response = match reply {
                    FakeReply::Ok(result) => json!({"v": 1, "id": id, "ok": true, "result": result}),
                    FakeReply::Err(error) => json!({"v": 1, "id": id, "ok": false, "error": error}),
                };
                let _ = writeln!(writer, "{response}");
                let _ = writer.flush();
            }
        });
        Self { sock, requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("lock").clone()
    }

    fn methods(&self) -> Vec<String> {
        self.requests().iter().filter_map(|r| r.get("method").and_then(Value::as_str).map(str::to_string)).collect()
    }

    fn count(&self) -> usize {
        self.requests.lock().expect("lock").len()
    }
}

struct Harness {
    _dir: TempDir,
    home: PathBuf,
    xdg: PathBuf,
    cwd: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).expect("mkdir proj");
        Self { _dir: dir, home, xdg, cwd }
    }

    fn root(&self) -> &Path {
        self._dir.path()
    }

    fn base_command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()))
            .env("CODINGHUB_TEST", "1")
            .env("CHUB_CONNECT_RETRIES", "0")
            .current_dir(&self.cwd);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[], None)
    }

    fn run_env(&self, args: &[&str], extra_env: &[(&str, &str)], sock: Option<&Path>) -> Output {
        let mut cmd = self.base_command(&bin());
        if let Some(sock) = sock {
            cmd.env("CODINGHUB_CORE_SOCK", sock);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.args(args).output().expect("run binary")
    }

    fn run_program(&self, program: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = self.base_command(program);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.args(args).output().expect("run program")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn default_handler(request: &Value) -> FakeReply {
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "core.health" => json!({
            "ok": true, "pid": 4242, "socketPath": "/tmp/core.sock",
            "herdr": {"connected": true, "lastEventMs": 0, "reconnects": 0, "seq": 7, "terminalCount": 2},
            "methods": ["core.health", "who.list"],
            "scriptsDir": "/tmp/scripts", "version": "1C", "protocolVersion": 1,
            "capabilities": [], "engines": {}
        }),
        "who.list" => json!({
            "projectRoot": "/proj", "via": "cwd", "mode": "M", "fullAccess": true, "verifierMode": "leader",
            "members": [{"role": "leader", "name": "leader", "position": "leader", "engine": "claude", "hcTerm": "w1", "nativeId": "n1", "status": "on", "note": ""}],
            "liveByTerm": {"w1": {"effectiveState": "idle"}}
        }),
        "hc.list" => json!({"fromCache": false, "seq": 1, "terminals": [
            {"address": "w1", "name": "leader", "state": "done", "effectiveState": "idle", "pid": 11, "cwd": "/proj"}
        ]}),
        "hc.get" => json!({"fromCache": false, "terminal": {"address": "w1", "name": "leader", "state": "done", "effectiveState": "idle", "pid": 11, "fgPid": 12, "cwd": "/proj", "status": {"state": "done"}}}),
        "project.resolve" => json!({"ok": true, "projectRoot": "/proj", "via": "cwd", "caller": {"role": "leader", "name": "leader", "position": "leader", "hcTerm": "w1", "inHc": true, "unmapped": false}}),
        "mail.read" => json!({"ok": true, "projectRoot": "/proj", "role": "leader", "count": 1, "delivered": [], "remaining": 0, "output": "hello mailbox\n"}),
        "mail.send" => json!({"projectRoot": "/proj", "id": "m1", "mailId": "m1", "from": "leader", "to": "supervisor", "output": "sent ok\n"}),
        "coord.nextId" => json!({"projectRoot": "/proj", "coordId": "C001", "owner": null, "replayed": false}),
        "ledger.read" => json!({"projectRoot": "/proj", "category": "tasks", "file": "ledger/tasks.md", "selector": null, "latest": null, "output": "ledger-body\n"}),
        "mail.admin.list" => json!({"ok": true, "caller": "leader", "count": 0, "letters": []}),
        "mail.admin.recall" | "mail.admin.retry" | "mail.admin.requeue" => json!({"ok": true, "id": "m1"}),
        "subcli.status" => json!({"jobs": []}),
        "subcli.worktree" => json!({"job": "subcli1-w", "worktree": "/proj/work/subcli/worktrees/subcli1-w", "branch": "subcli/subcli1-w", "baseSha": "abc"}),
        "subcli.attachInfo" => json!({"job": "subcli1-t", "backend": "tmux", "tmuxSocket": "codinghub", "tmuxSession": "s", "command": "tmux attach -t s"}),
        "watchdog.tick" => json!({"ok": true, "dir": "/proj", "count": 3}),
        "watchdog.start" => json!({"ok": true, "dir": "/proj", "existed": false, "initialTickRan": true}),
        "watchdog.stop" => json!({"ok": true, "dir": "/proj", "removed": true}),
        "seat.env" => json!({"ok": true, "project": {"ok": true, "root": "/proj", "changed": false, "count": 1, "labelsUpdated": []}, "projects": []}),
        "decision.nextId" => json!({"ok": true, "id": "D-042", "num": 42}),
        "decision.append" => json!({"ok": true, "id": "D-042"}),
        "decision.amend" => json!({"ok": true, "id": "D-042", "insertedAt": 10}),
        "schedule.list" => json!({"projectRoot": "/proj", "tasks": []}),
        "schedule.upsert" => json!({"task": {"id": "sch-1", "name": "n", "to": "leader", "message": "m", "trigger": {"kind": "daily", "hour": 9, "minute": 30}, "enabled": true, "nextRunAt": "2026-01-01T09:30:00.000Z"}, "tasks": []}),
        "schedule.toggle" => json!({"task": {"id": "sch-1", "enabled": true}, "tasks": []}),
        "schedule.runNow" => json!({"ok": true, "task": {"id": "sch-1"}, "mailId": "mm1", "error": null}),
        "schedule.delete" => json!({"deleted": true, "id": "sch-1", "tasks": []}),
        "rotate.search" => json!({"keyword": "kw", "limit": 3, "hits": [{"file": "f.md", "line": 1, "snippet": "kw hit"}]}),
        "rotate.prepare" | "rotate.exec" | "rotate.complete" | "rotate.cancel" | "rotate.force" | "rotate.adopt" => json!({"ok": true}),
        "seat.revive" => json!({"ok": true, "seat": "leader"}),
        _ => json!({"ok": true}),
    };
    FakeReply::Ok(result)
}

#[test]
fn offline_commands_work_without_core() {
    let h = Harness::new();
    // help (en + zh via flag)
    let out = h.run(&["--help"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("CodingHub CLI"), "{}", stdout(&out));
    let out = h.run(&["help", "hc"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("hc ls"));
    let out = h.run(&["--lang", "zh", "--help"]);
    assert!(stdout(&out).contains("统一内核"), "{}", stdout(&out));
    let out = h.run(&["bogus-command"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("Unknown command"));

    // version offline (embedded from initializer/package.json, never crate 0.1.0)
    let pkg_json: Value = serde_json::from_str(include_str!("../../../initializer/package.json")).expect("package.json");
    let expected_ver = pkg_json.get("version").and_then(Value::as_str).expect("pkg version");
    assert_ne!(expected_ver, "0.1.0");
    let out = h.run(&["version"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out).trim(), format!("codinghub v{expected_ver}"), "{}", stdout(&out));
    let out = h.run(&["version", "--json"]);
    let parsed: Value = serde_json::from_str(stdout(&out).trim()).expect("version json");
    assert_eq!(parsed.get("name").and_then(Value::as_str), Some("codinghub"));
    assert_eq!(parsed.get("version").and_then(Value::as_str), Some(expected_ver));
    let out = h.run(&["-v"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out).trim(), format!("codinghub v{expected_ver}"));

    // lang show/set persisted 0600
    let out = h.run(&["lang", "zh", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let config = h.xdg.join("codinghub/cli.json");
    let body = std::fs::read_to_string(&config).expect("cli.json");
    let parsed: Value = serde_json::from_str(&body).expect("cli.json parse");
    assert_eq!(parsed.get("lang").and_then(Value::as_str), Some("zh"));
    assert_eq!(parsed.get("version").and_then(Value::as_i64), Some(1));
    let mode = std::fs::metadata(&config).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let out = h.run(&["lang", "--json"]);
    let parsed: Value = serde_json::from_str(stdout(&out).trim()).expect("lang json");
    assert_eq!(parsed.get("lang").and_then(Value::as_str), Some("zh"));
    assert_eq!(parsed.get("configured").and_then(Value::as_str), Some("zh"));

    // mcp config (json + text, codex toml with null snippet)
    let out = h.run(&["mcp", "config", "--engine", "codex", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let parsed: Value = serde_json::from_str(stdout(&out).trim()).expect("mcp config");
    assert_eq!(parsed.get("engine").and_then(Value::as_str), Some("codex"));
    assert!(parsed.get("snippet").is_some_and(Value::is_null));
    assert!(parsed.get("content").and_then(Value::as_str).is_some_and(|c| c.contains("[mcp_servers.codinghub]")));
    let out = h.run(&["mcp", "config"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("# 目标配置路径："), "{}", stdout(&out));
    let out = h.run(&["--lang", "en", "mcp", "config"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("# Target config path:"), "{}", stdout(&out));
    let out = h.run(&["mcp", "config", "--engine", "bogus"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn core_down_and_test_isolation_exit_3_human_messages() {
    let h = Harness::new();
    // explicit dead socket, en + zh human messages
    let dead = h.root().join("nope.sock");
    let out = h.run_env(&["status"], &[], Some(&dead));
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(stderr(&out).contains("Cannot connect to the core service"), "{}", stderr(&out));
    assert!(stderr(&out).contains("codinghub.service status"), "{}", stderr(&out));
    let out = h.run_env(&["--lang", "zh", "status"], &[], Some(&dead));
    assert_eq!(out.status.code(), Some(3));
    assert!(stderr(&out).contains("无法连接内核服务"), "{}", stderr(&out));
    // test isolation: CODINGHUB_TEST=1 without a socket refuses the host
    let out = h.run(&["status"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(stderr(&out).contains("Test isolation"), "{}", stderr(&out));
}

#[test]
fn native_rpc_roundtrips() {
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();

    let out = h.run_env(&["status"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("pid: 4242"), "{}", stdout(&out));
    assert!(stdout(&out).contains("core.health"), "{}", stdout(&out));

    let out = h.run_env(&["who"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("leader"), "{}", stdout(&out));

    let out = h.run_env(&["hc", "ls"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("w1"), "{}", stdout(&out));

    let out = h.run_env(&["hc", "get", "w1"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("fgPid: 12"), "{}", stdout(&out));

    let out = h.run_env(&["resolve"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("projectRoot: /proj"), "{}", stdout(&out));

    let out = h.run_env(&["mail", "read"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "hello mailbox\n");

    let out = h.run_env(&["mail", "list", "--json"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let out = h.run_env(&["mail", "recall", "m42"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let out = h.run_env(&["read", "tasks"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "ledger-body\n");

    // selector/latest mutual exclusion is a local error (no RPC)
    let before = core.count();
    let out = h.run_env(&["read", "tasks", "1", "--latest", "2"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(core.count(), before);

    let out = h.run_env(&["send", "--next-id"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "C001\n");

    let methods = core.methods();
    for expected in ["core.health", "who.list", "hc.list", "hc.get", "project.resolve", "mail.read", "mail.admin.list", "mail.admin.recall", "ledger.read", "coord.nextId"] {
        assert!(methods.iter().any(|m| m == expected), "missing {expected} in {methods:?}");
    }
    // envelope shape
    let first = core.requests()[0].clone();
    assert_eq!(first.get("v").and_then(Value::as_i64), Some(1));
    assert!(first.get("caller").is_some_and(Value::is_object));
    assert!(first.get("id").is_some());
}

#[test]
fn send_file_absolute_relative_and_escape() {
    let h = Harness::new();
    let proj = h.cwd.clone();
    let coord = proj.join("work/coordination");
    let stage_old = proj.join("work/stages/001-old");
    let stage_new = proj.join("work/stages/002-active");
    for dir in [&coord, &stage_old, &stage_new] {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    std::fs::write(coord.join("note.md"), "coord body").expect("coord file");
    std::fs::write(stage_old.join("note.md"), "old body").expect("old file");
    std::fs::write(stage_new.join("note.md"), "active body").expect("active file");
    std::fs::write(coord.join("empty.md"), "").expect("empty file");
    std::fs::write(h.root().join("outside.md"), "outside").expect("outside file");

    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();
    let last_file_param = |core: &FakeCore| -> Option<String> {
        core.requests().iter().rev().find_map(|r| r.pointer("/params/file").and_then(Value::as_str).map(str::to_string))
    };

    // absolute path inside work/coordination -> allowed, passed through verbatim
    let abs = coord.join("note.md").to_string_lossy().into_owned();
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &abs], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(last_file_param(&core).as_deref(), Some(abs.as_str()));

    // relative path -> allowed
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", "work/coordination/note.md"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(last_file_param(&core).as_deref(), Some("work/coordination/note.md"));

    // absolute path with .. segments that normalizes inside -> allowed
    let dotted = format!("{}/../coordination/note.md", coord.display());
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &dotted], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    // active stage (highest NNN) absolute path -> allowed
    let active_abs = stage_new.join("note.md").to_string_lossy().into_owned();
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &active_abs], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let before = core.count();
    // escaping the boundary -> local INVALID_PARAMS exit 2, no RPC
    let outside_abs = h.root().join("outside.md").to_string_lossy().into_owned();
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &outside_abs], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(stderr(&out).contains("INVALID_PARAMS"), "{}", stderr(&out));
    assert_eq!(core.count(), before);

    // inactive stage -> rejected
    let old_abs = stage_old.join("note.md").to_string_lossy().into_owned();
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &old_abs], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(core.count(), before);

    // .. traversal relative escape -> rejected
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", "../outside.md"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(core.count(), before);

    // empty / nonexistent inside the boundary -> rejected locally
    let empty_abs = coord.join("empty.md").to_string_lossy().into_owned();
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &empty_abs], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    let missing_abs = coord.join("missing.md").to_string_lossy().into_owned();
    let out = h.run_env(&["send", "supervisor", "--type", "ask", "--file", &missing_abs], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(core.count(), before);
}

#[test]
fn subcli_worktree_repo_and_attach_info_first() {
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();

    let out = h.run_env(&["subcli", "worktree", "--title", "My Title", "--repo", "repo"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("subcli.worktree"));
    assert_eq!(req.pointer("/params/repo").and_then(Value::as_str), Some("repo"));
    assert_eq!(req.pointer("/params/title").and_then(Value::as_str), Some("My Title"));

    let before = core.count();
    // Create a stub `tmux` executable to verify `subcli attach` actually
    // invokes tmux in-process with inherited stdio instead of printing a command.
    let stub_dir = h.root().join("stub-bin");
    std::fs::create_dir_all(&stub_dir).expect("stub dir");
    let stub_tmux = stub_dir.join("tmux");
    let args_log = h.root().join("tmux-args.txt");
    std::fs::write(
        &stub_tmux,
        format!("#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > \"{}\"\necho \"ATTACHED:$*\"\nexit 7\n", args_log.display()),
    )
    .expect("write stub tmux");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub_tmux, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    }
    let path_env = format!("{}:{}", stub_dir.display(), std::env::var("PATH").unwrap_or_default());

    let out = h.run_env(&["subcli", "attach", "subcli1-t"], &[("PATH", &path_env)], Some(&sock));
    assert_eq!(out.status.code(), Some(7), "expected tmux exit code propagated: {}", stderr(&out));
    assert!(stdout(&out).contains("ATTACHED:-L codinghub attach -r -t s"), "{}", stdout(&out));
    let logged = std::fs::read_to_string(&args_log).expect("args log");
    let args_lines: Vec<&str> = logged.lines().collect();
    assert_eq!(args_lines, vec!["-L", "codinghub", "attach", "-r", "-t", "s"]);
    let reqs = core.requests();
    assert_eq!(reqs.len(), before + 1, "attach must make exactly one attachInfo call");
    assert_eq!(reqs[before].get("method").and_then(Value::as_str), Some("subcli.attachInfo"));
    assert_eq!(reqs[before].pointer("/params/job").and_then(Value::as_str), Some("subcli1-t"));

    // worktree backend: missing path exits 4; existing path prints worktree path.
    let wt_existing = h.root().join("wt-ok");
    std::fs::create_dir_all(&wt_existing).expect("wt dir");
    let wt_core = FakeCore::start(h.root().join("wt-core.sock"), {
        let wt_ok = wt_existing.to_string_lossy().into_owned();
        move |req| match req.get("method").and_then(Value::as_str) {
            Some("subcli.attachInfo") if req.pointer("/params/job").and_then(Value::as_str) == Some("wt-missing") => {
                FakeReply::Ok(json!({"job": "wt-missing", "backend": "worktree", "worktree": "/nonexistent/wt"}))
            }
            Some("subcli.attachInfo") if req.pointer("/params/job").and_then(Value::as_str) == Some("wt-ok") => {
                FakeReply::Ok(json!({"job": "wt-ok", "backend": "worktree", "worktree": wt_ok}))
            }
            Some("subcli.attachInfo") if req.pointer("/params/job").and_then(Value::as_str) == Some("herdr-1") => {
                FakeReply::Ok(json!({"job": "herdr-1", "backend": "herdr", "herdrAddress": "t9ab"}))
            }
            _ => default_handler(req),
        }
    });
    let out = h.run_env(&["subcli", "attach", "wt-missing"], &[], Some(&wt_core.sock));
    assert_eq!(out.status.code(), Some(4));
    let out = h.run_env(&["subcli", "attach", "wt-ok"], &[], Some(&wt_core.sock));
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out).trim(), format!("worktree {}", wt_existing.display()));
    let out = h.run_env(&["subcli", "attach", "herdr-1"], &[], Some(&wt_core.sock));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("hc read t9ab"), "{}", stdout(&out));

    // inside a subcli job attach is forbidden locally
    let out = h.run_env(&["subcli", "attach", "subcli1-t"], &[("CODINGHUB_SUBCLI_JOB", "subcli1-x")], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("SUBCLI_FORBIDDEN"), "{}", stderr(&out));
    assert_eq!(core.count(), before + 1);
}

#[test]
fn watchdog_rotate_seatenv_decision_schedule_rpc() {
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();

    for (args, method) in [
        (vec!["watchdog", "start"], "watchdog.start"),
        (vec!["watchdog", "stop"], "watchdog.stop"),
        (vec!["watchdog", "tick"], "watchdog.tick"),
        (vec!["watchdog"], "watchdog.tick"),
    ] {
        let out = h.run_env(&args, &[], Some(&sock));
        assert_eq!(out.status.code(), Some(0), "{args:?} {}", stderr(&out));
        assert_eq!(core.methods().last().map(String::as_str), Some(method), "{args:?}");
    }

    // rotate --search with and without a role
    let out = h.run_env(&["rotate", "leader", "--search", "kw", "--limit", "3", "--json"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let parsed: Value = serde_json::from_str(stdout(&out).trim()).expect("rotate json");
    assert_eq!(parsed.get("keyword").and_then(Value::as_str), Some("kw"));
    let req = core.requests().last().cloned().expect("request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.search"));
    assert_eq!(req.pointer("/params/keyword").and_then(Value::as_str), Some("kw"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("leader"));

    let out = h.run_env(&["rotate", "--search", "kw2", "--json"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("rotate.search"));

    let out = h.run_env(&["rotate", "leader", "--prepare"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("rotate.prepare"));

    let out = h.run_env(&["seat-env", "--all"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("seat.env"));
    assert_eq!(req.pointer("/params/all").and_then(Value::as_bool), Some(true));

    let out = h.run_env(&["decision", "--next-id", "--from", "leader"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("decision.nextId"));

    // decision append reads --body-file locally
    let body_file = h.cwd.join("decision-body.md");
    std::fs::write(&body_file, "- **【增补 x】** body").expect("body file");
    let out = h.run_env(
        &["decision", "--append", "--title", "My Title", "--body-file", body_file.to_str().expect("utf8")],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("decision.append"));
    assert_eq!(req.pointer("/params/title").and_then(Value::as_str), Some("My Title"));
    assert!(req.pointer("/params/body").and_then(Value::as_str).is_some_and(|b| b.contains("增补")));

    let out = h.run_env(&["decision", "--amend", "--id", "D-001", "--body-file", body_file.to_str().expect("utf8")], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("decision.amend"));

    // schedule lifecycle
    let out = h.run_env(&["schedule", "list"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("No scheduled tasks"), "{}", stdout(&out));
    let out = h.run_env(
        &["schedule", "add", "--name", "n", "--to", "leader", "--message", "hi", "--daily", "09:30"],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("schedule.upsert"));
    assert_eq!(req.pointer("/params/task/trigger/kind").and_then(Value::as_str), Some("daily"));
    assert_eq!(req.pointer("/params/task/trigger/hour").and_then(Value::as_i64), Some(9));

    let out = h.run_env(&["schedule", "add", "--name", "n", "--to", "leader", "--message", "hi", "--daily", "25:00"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));

    let out = h.run_env(&["schedule", "enable", "sch-1"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("schedule.toggle"));
    let out = h.run_env(&["schedule", "run", "sch-1"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("schedule.runNow"));
    assert!(stdout(&out).contains("mailId: mm1"), "{}", stdout(&out));
    let out = h.run_env(&["schedule", "delete", "sch-1"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(core.methods().last().map(String::as_str), Some("schedule.delete"));
}

#[test]
fn subcli_spawn_params() {
    let h = Harness::new();
    let core = FakeCore::start(
        h.root().join("core.sock"),
        |req| {
            if req.get("method").and_then(Value::as_str) == Some("subcli.spawn") {
                FakeReply::Ok(json!({"ok": true}))
            } else {
                default_handler(req)
            }
        },
    );
    let sock = core.sock.clone();
    let out = h.run_env(
        &["subcli", "spawn", "--task", "task.md", "--subcli", "subcli2", "--role", "write", "--allow-dirty-base"],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("subcli.spawn"));
    assert_eq!(req.pointer("/params/file").and_then(Value::as_str), Some("task.md"));
    assert_eq!(req.pointer("/params/subcli").and_then(Value::as_str), Some("subcli2"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("write"));
    assert_eq!(req.pointer("/params/allowDirtyBase").and_then(Value::as_bool), Some(true));
}

#[test]
fn subcli_discard_force_and_help() {
    let h = Harness::new();
    let core = FakeCore::start(
        h.root().join("core.sock"),
        |req| match req.get("method").and_then(Value::as_str) {
            Some("subcli.discard") | Some("subcli.merge") | Some("subcli.cancel") => FakeReply::Ok(json!({"ok": true})),
            _ => default_handler(req),
        },
    );
    let sock = core.sock.clone();

    let out = h.run_env(&["subcli", "discard", "subcli2-a", "--force"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("discard force request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("subcli.discard"));
    assert_eq!(req.pointer("/params/job").and_then(Value::as_str), Some("subcli2-a"));
    assert_eq!(req.pointer("/params/force").and_then(Value::as_bool), Some(true));

    let out = h.run_env(&["subcli", "discard", "subcli2-b"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("discard plain request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("subcli.discard"));
    assert_eq!(req.pointer("/params/job").and_then(Value::as_str), Some("subcli2-b"));
    assert!(req.pointer("/params/force").is_none(), "expected no force field: {req}");

    let out = h.run_env(&["subcli", "merge", "subcli2-c", "--force"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("merge force request");
    assert_eq!(req.get("method").and_then(Value::as_str), Some("subcli.merge"));
    assert_eq!(req.pointer("/params/job").and_then(Value::as_str), Some("subcli2-c"));
    assert_eq!(req.pointer("/params/force").and_then(Value::as_bool), Some(true));

    let out = h.run_env(&["subcli", "cancel", "subcli2-d", "--force"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2), "cancel should reject --force: {}", stdout(&out));

    let out_zh = h.run_env(&["--lang", "zh", "subcli", "--help"], &[], None);
    assert_eq!(out_zh.status.code(), Some(0), "{}", stderr(&out_zh));
    let help_zh = stdout(&out_zh);
    assert!(help_zh.contains("discard <job> [--force]") && help_zh.contains("merge <job> [--force]"), "{help_zh}");
    assert!(help_zh.contains("会丢掉工作树里没提交的内容"), "{help_zh}");

    let out_en = h.run_env(&["--lang", "en", "subcli", "--help"], &[], None);
    assert_eq!(out_en.status.code(), Some(0), "{}", stderr(&out_en));
    let help_en = stdout(&out_en);
    assert!(help_en.contains("discard <job> [--force]") && help_en.contains("merge <job> [--force]"), "{help_en}");
    assert!(help_en.contains("drops uncommitted changes in the worktree"), "{help_en}");
}

#[test]
fn c1414_cli_parity_and_mcp_bad_utf8() {
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), |req| {
        FakeReply::Ok(json!({"ok": true, "echoMethod": req["method"], "echoParams": req["params"]}))
    });
    let sock = core.sock.clone();

    // watchdog without subcommand prints help (exit 0), does NOT call RPC
    let before = core.count();
    let out = h.run_env(&["watchdog"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("watchdog"), "{}", stdout(&out));
    assert_eq!(core.count(), before);

    // rotate --prepare --hard-fallback sends hardFallback: true
    let out = h.run_env(&["rotate", "leader", "--prepare", "--hard-fallback"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("rotate req");
    assert_eq!(req.pointer("/params/hardFallback").and_then(Value::as_bool), Some(true));
    assert!(req.pointer("/params/hard-fallback").is_none(), "{req}");

    // empty --idempotency-key rejected
    let out = h.run_env(&["rotate", "leader", "--prepare", "--idempotency-key", ""], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    let out = h.run_env(&["decision", "--next-id", "--idempotency-key", "   "], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));

    // leading zeros rejected
    let out = h.run_env(&["read", "tasks", "--latest", "05"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    let out = h.run_env(&["who", "--timeout-ms", "001000"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));

    // invalid --at timezone minute & year < 100 rejected
    let out = h.run_env(&["schedule", "add", "--name", "n", "--to", "leader", "--message", "m", "--at", "2026-01-01 12:00+05:99"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    let out = h.run_env(&["schedule", "add", "--name", "n", "--to", "leader", "--message", "m", "--at", "0099-01-01 00:00"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));

    // extra positional args rejected on merge/kickoff/adopt/worktree
    for bad in [
        vec!["subcli", "merge", "job1", "extra"],
        vec!["subcli", "kickoff", "extra", "--stage", "185", "--to", "supervisor"],
        vec!["subcli", "adopt", "job1", "extra", "--to", "supervisor"],
        vec!["subcli", "worktree", "extra", "--title", "t"],
    ] {
        let out = h.run_env(&bad, &[], Some(&sock));
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad:?}: {}", stdout(&out));
    }

    // MCP recovers from invalid UTF-8 line (-32700) and answers the next valid request
    let mut cmd = h.base_command(&bin());
    cmd.env("CODINGHUB_CORE_SOCK", &sock)
        .args(["mcp", "--role", "leader"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn mcp");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin.write_all(b"\xff\xfe{\"broken\":true}\n").unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"})).unwrap();
    }
    let output = child.wait_with_output().expect("wait mcp");
    let frames: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("json frame"))
        .collect();
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0].pointer("/error/code").and_then(Value::as_i64), Some(-32700));
    assert_eq!(frames[1].get("id").and_then(Value::as_i64), Some(9));
    assert!(frames[1].pointer("/result/tools").is_some());
}

fn run_mcp(h: &Harness, sock: Option<&Path>, role: Option<&str>, extra_env: &[(&str, &str)], lines: &[Value]) -> (i32, Vec<Value>) {
    let mut cmd = h.base_command(&bin());
    if let Some(sock) = sock {
        cmd.env("CODINGHUB_CORE_SOCK", sock);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if let Some(role) = role {
        cmd.args(["mcp", "--role", role]);
    } else {
        cmd.arg("mcp");
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn mcp");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for line in lines {
            writeln!(stdin, "{line}").expect("write mcp line");
        }
    }
    let output = child.wait_with_output().expect("wait mcp");
    let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
    let responses: Vec<Value> = stdout_text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).expect("mcp frame json")).collect();
    (output.status.code().unwrap_or(-1), responses)
}

fn tool_text(response: &Value) -> String {
    response.pointer("/result/content/0/text").and_then(Value::as_str).unwrap_or("").to_string()
}

#[test]
fn mcp_stdio_tool_names_and_guards() {
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();
    let lines = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "nope", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "codinghub_send", "arguments": {"freeText": ["x"]}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "codinghub_mail_read", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "codinghub_subcli", "arguments": {"args": ["attach", "job1"]}}}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "codinghub_subcli", "arguments": {"args": ["status", "--json"]}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 8, "method": "ping", "params": {}}),
    ];
    let (code, responses) = run_mcp(&h, Some(&sock), Some("leader"), &[], &lines);
    assert_eq!(code, 0);
    let by_id: HashMap<i64, Value> = responses.iter().filter_map(|r| r.get("id").and_then(Value::as_i64).map(|id| (id, r.clone()))).collect();
    assert_eq!(by_id[&1].pointer("/result/protocolVersion").and_then(Value::as_str), Some("2024-11-05"));
    let tools = by_id[&2].pointer("/result/tools").and_then(Value::as_array).expect("tools");
    let names: Vec<&str> = tools.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).collect();
    // original three tool names, never renamed, all carrying the codinghub_ prefix
    assert_eq!(names, vec!["codinghub_mail_read", "codinghub_send", "codinghub_subcli"]);
    assert_eq!(by_id[&3].pointer("/error/code").and_then(Value::as_i64), Some(-32602));
    assert!(tool_text(&by_id[&4]).contains("freeText"));
    assert_eq!(by_id[&4].pointer("/result/isError").and_then(Value::as_bool), Some(true));
    assert_eq!(tool_text(&by_id[&5]), "hello mailbox\n");
    assert!(tool_text(&by_id[&6]).contains("attach"));
    assert_eq!(by_id[&6].pointer("/result/isError").and_then(Value::as_bool), Some(true));
    assert_eq!(by_id[&7].pointer("/result/isError").and_then(Value::as_bool), Some(false), "{}", tool_text(&by_id[&7]));
    assert!(core.methods().contains(&"subcli.status".to_string()), "{:?}", core.methods());
    assert!(by_id.contains_key(&8));

    // verifier sees only the first two tools and cannot call subcli
    let (code, responses) = run_mcp(
        &h,
        Some(&sock),
        Some("verifier"),
        &[],
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "codinghub_subcli", "arguments": {"args": ["status"]}}}),
        ],
    );
    assert_eq!(code, 0);
    let list = responses.iter().find(|r| r.get("id").and_then(Value::as_i64) == Some(1)).expect("list frame");
    let names: Vec<String> = list.pointer("/result/tools").and_then(Value::as_array).map(|arr| arr.iter().filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string)).collect()).unwrap_or_default();
    assert_eq!(names, vec!["codinghub_mail_read".to_string(), "codinghub_send".to_string()]);
    let call = responses.iter().find(|r| r.get("id").and_then(Value::as_i64) == Some(2)).expect("call frame");
    assert!(tool_text(call).contains("verifier"), "{}", tool_text(call));

    // inside a subcli job: empty catalog + forbidden call text
    let (code, responses) = run_mcp(
        &h,
        Some(&sock),
        Some("leader"),
        &[("CODINGHUB_SUBCLI_JOB", "subcli1-x")],
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "codinghub_mail_read", "arguments": {}}}),
        ],
    );
    assert_eq!(code, 0);
    let list = responses.iter().find(|r| r.get("id").and_then(Value::as_i64) == Some(1)).expect("list");
    assert_eq!(list.pointer("/result/tools").and_then(Value::as_array).map(Vec::len), Some(0));
    let call = responses.iter().find(|r| r.get("id").and_then(Value::as_i64) == Some(2)).expect("call");
    assert!(tool_text(call).contains("SUBCLI_FORBIDDEN"), "{}", tool_text(call));

    // unknown tool stays -32602 even inside a subcli job (guard order)
    let (_code, responses) = run_mcp(
        &h,
        Some(&sock),
        Some("leader"),
        &[("CODINGHUB_SUBCLI_JOB", "subcli1-x")],
        &[json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "tool_nope", "arguments": {}}})],
    );
    assert_eq!(responses[0].pointer("/error/code").and_then(Value::as_i64), Some(-32602));
}

#[test]
fn rpc_error_exit_codes_from_server_and_table() {
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), |req| {
        match req.get("method").and_then(Value::as_str) {
            Some("who.list") => FakeReply::Err(json!({"code": "SUBCLI_FORBIDDEN", "message": "not here", "exitCode": 2})),
            Some("hc.list") => FakeReply::Err(json!({"code": "FORBIDDEN_VERIFIER_SUBCLI", "message": "verifier no"})),
            _ => FakeReply::Err(json!({"code": "KICKOFF_REQUIRED", "message": "kick first"})),
        }
    });
    let sock = core.sock.clone();
    let out = h.run_env(&["who"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("[SUBCLI_FORBIDDEN] Forbidden inside a subcli job: not here"), "{}", stderr(&out));
    // missing exitCode -> table lookup (verifier subcli = 4, kickoff = 6)
    let out = h.run_env(&["hc", "ls"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    let out = h.run_env(&["status"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(6), "{}", stderr(&out));
}

#[test]
fn plugin_forwarding_traversal_and_bypass() {
    let h = Harness::new();
    let plugins = h.xdg.join("codinghub/plugins");
    let demo = plugins.join("demo");
    std::fs::create_dir_all(&demo).expect("mkdir demo");
    std::fs::write(
        demo.join("plugin.json"),
        json!({"apiVersion": "plugin-api-v1", "switchKey": "plugin_demo", "name": "demo", "commands": {"demo-cmd": "run.sh"}}).to_string(),
    )
    .expect("manifest");
    let script = demo.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho plugin-ran \"$@\"\necho core-bin=$CODINGHUB_CORE_BIN\nexit 7\n").expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(plugins.join("plugins.conf"), "plugin_demo=1\n").expect("conf");

    let out = h.run(&["demo-cmd", "hello"]);
    assert_eq!(out.status.code(), Some(7), "{}", stderr(&out));
    assert!(stdout(&out).contains("plugin-ran demo-cmd hello"), "{}", stdout(&out));
    assert!(stdout(&out).contains("core-bin="), "{}", stdout(&out));

    // bypass switch falls back to the built-in CLI (unknown command)
    let out = h.run_env(&["demo-cmd"], &[("CODINGHUB_BYPASS_PLUGIN_OVERRIDE", "1")], None);
    assert_eq!(out.status.code(), Some(2));

    // ../ traversal must fail closed with exit 2 and never run the target
    let evil = plugins.join("evil");
    std::fs::create_dir_all(&evil).expect("mkdir evil");
    std::fs::write(
        evil.join("plugin.json"),
        json!({"apiVersion": "plugin-api-v1", "switchKey": "plugin_evil", "name": "evil", "commands": {"evil-cmd": "../outside.sh"}}).to_string(),
    )
    .expect("manifest");
    std::fs::write(plugins.join("outside.sh"), "#!/bin/sh\necho ESCAPED\n").expect("outside");
    std::fs::write(plugins.join("plugins.conf"), "plugin_demo=1\nplugin_evil=1\n").expect("conf2");
    let out = h.run(&["evil-cmd"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(stderr(&out).contains("escapes plugin directory"), "{}", stderr(&out));
    assert!(!stdout(&out).contains("ESCAPED"));
}

#[test]
fn argv0_dispatch_chub_and_codinghub_auth() {
    let h = Harness::new();
    let chub = h.root().join("chub");
    symlink(bin(), &chub).expect("symlink chub");
    let out = h.run_program(&chub, &["--help"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("codinghub"), "{}", stdout(&out));

    let auth_bin = h.root().join("codinghub-auth");
    symlink(bin(), &auth_bin).expect("symlink codinghub-auth");
    let out = h.run_program(&auth_bin, &["status"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("账号"), "{}", stdout(&out));
    let auth_file = h.home.join(".config/codinghub/auth.json");
    assert!(auth_file.exists(), "auth store created under isolated HOME");
    let mode = std::fs::metadata(&auth_file).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // token generation via argv0 form stores only the sha256 hash
    let out = h.run_program(&auth_bin, &["token"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    let token_line = text.lines().find(|l| l.trim().contains('-') && l.trim().len() == 19).expect("token line");
    let token = token_line.trim().to_string();
    let raw = token.replace('-', "");
    assert_eq!(raw.len(), 16);
    let state: Value = serde_json::from_str(&std::fs::read_to_string(&auth_file).expect("auth")).expect("parse");
    assert_eq!(
        state.pointer("/pendingToken/tokenHash").and_then(Value::as_str),
        Some(codinghub_cli::auth::sha256_hex(&raw).as_str())
    );

    // passwd via argv0 rotates the hash (length rules enforced)
    let out = h.run_program(&auth_bin, &["passwd", "--password", "123"], &[]);
    assert_eq!(out.status.code(), Some(2));
    let out = h.run_program(&auth_bin, &["passwd", "--password", "brand-new-pw"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let state: Value = serde_json::from_str(&std::fs::read_to_string(&auth_file).expect("auth")).expect("parse");
    let stored = state.get("passwordHash").and_then(Value::as_str).unwrap_or("");
    assert!(codinghub_cli::auth::verify_password("brand-new-pw", stored));

    // `codinghub auth status` through the main binary behaves the same
    let out = h.run(&["auth", "status"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("账号"));
}

#[test]
fn health_probe_cli_ok_and_fail_still_exit_zero() {
    fn serve(status: u16) -> (u16, std::thread::JoinHandle<()>) {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").expect("bind tcp");
        let port = tcp.local_addr().expect("addr").port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = tcp.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = "{}";
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    let h = Harness::new();
    let state_file = h.root().join("hp-state.json");
    let log_file = h.root().join("hp.log");
    let (port, handle) = serve(200);
    let out = h.run_env(
        &["health-probe"],
        &[
            ("CODINGHUB_HEALTH_PROBE_URL", &format!("http://127.0.0.1:{port}/_portal/health")),
            ("CODINGHUB_HEALTH_PROBE_STATE_FILE", state_file.to_str().expect("utf8")),
            ("CODINGHUB_HEALTH_PROBE_LOG_FILE", log_file.to_str().expect("utf8")),
        ],
        None,
    );
    let _ = handle.join();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let line = stdout(&out);
    let cols: Vec<&str> = line.trim_end_matches(['\r', '\n']).split('\t').collect();
    assert_eq!(cols.len(), 8, "{line}");
    assert_eq!(cols[1], "ok");

    // unreachable target: probe failure still exits 0 with a fail line
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let dead_port = listener.local_addr().expect("addr").port();
    drop(listener);
    let out = h.run_env(
        &["health-probe"],
        &[
            ("CODINGHUB_HEALTH_PROBE_URL", &format!("http://127.0.0.1:{dead_port}/_portal/health")),
            ("CODINGHUB_HEALTH_PROBE_STATE_FILE", state_file.to_str().expect("utf8")),
            ("CODINGHUB_HEALTH_PROBE_LOG_FILE", log_file.to_str().expect("utf8")),
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("\tfail\t"), "{}", stdout(&out));
    let log = std::fs::read_to_string(&log_file).expect("log");
    assert_eq!(log.lines().count(), 2);
}

#[test]
fn claude_statusline_passthrough_and_127() {
    let h = Harness::new();
    let fake_bin = h.root().join("fakebin");
    std::fs::create_dir_all(&fake_bin).expect("mkdir");
    let script = fake_bin.join("codinghub-core");
    std::fs::write(&script, "#!/bin/sh\necho core \"$@\"\nexit 5\n").expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!("{}:/usr/bin:/bin", fake_bin.display());
    // Run from an isolated dir so a sibling `codinghub-core` in
    // `CARGO_TARGET_DIR/debug/` cannot shadow `fake_bin/codinghub-core` on PATH.
    // Hard-link avoids opening the executable for writing (eliminates ETXTBSY / Text file busy).
    let isolated_bin = h.root().join("iso-cli/codinghub");
    std::fs::create_dir_all(isolated_bin.parent().unwrap()).expect("mkdir iso");
    if std::fs::hard_link(bin(), &isolated_bin).is_err() {
        let tmp_bin = h.root().join(format!("iso-cli/.codinghub.tmp.{}", std::process::id()));
        std::fs::copy(bin(), &tmp_bin).expect("copy codinghub");
        std::fs::rename(&tmp_bin, &isolated_bin).expect("rename codinghub");
    }
    // ETXTBSY 兜底：刚拷贝/硬链出的可执行文件仍可能被写句柄占用，
    // 启动遇 Text file busy 时最多重试 20 次、每次隔 50 ms。
    fn run_iso(cmd: &mut Command) -> Output {
        let mut retries = 0;
        loop {
            match cmd.output() {
                Ok(out) => return out,
                Err(err)
                    if retries < 20
                        && (err.kind() == std::io::ErrorKind::ExecutableFileBusy
                            || err.raw_os_error() == Some(26)) =>
                {
                    retries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(err) => panic!("run iso codinghub: {err}"),
            }
        }
    }
    let mut cmd = h.base_command(&isolated_bin);
    cmd.env("PATH", &path).args(["claude-statusline", "foo", "bar"]);
    let out = run_iso(&mut cmd);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    assert!(stdout(&out).contains("core claude-statusline foo bar"), "{}", stdout(&out));

    // nowhere to be found -> 127 with the exact stderr line
    let empty_path = h.root().join("emptybin");
    std::fs::create_dir_all(&empty_path).expect("mkdir");
    let mut cmd = h.base_command(&isolated_bin);
    cmd.env("PATH", empty_path.to_str().expect("utf8")).args(["claude-statusline"]);
    let out = run_iso(&mut cmd);
    assert_eq!(out.status.code(), Some(127), "{}", stdout(&out));
    assert!(stderr(&out).contains("codinghub-core binary not found"), "{}", stderr(&out));
}

#[test]
fn flag_matrix_rotate_revive_watchdog_seatenv_mail_admin() {
    // C1414 #10: every legacy (chub.mjs / scripts/*.mjs) flag spelling
    // must land on the exact frozen RPC field name in `params` (or the
    // request envelope for --timeout-ms/--idempotency-key), never on a
    // dashed/snake-case lookalike.
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();
    let proj = h.cwd.to_string_lossy().into_owned();

    let run_ok = |args: &[&str]| -> Value {
        let out = h.run_env(args, &[], Some(&sock));
        assert_eq!(out.status.code(), Some(0), "{args:?} {}", stderr(&out));
        core.requests().last().cloned().expect("captured request")
    };

    // --- rotate actions: positional role -> role/seat/name + action ---
    let req = run_ok(&["rotate", "leader", "--prepare"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.prepare"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/seat").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/name").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/action").and_then(Value::as_str), Some("prepare"));
    assert!(req.pointer("/params/projectRoot").is_none(), "{req}");

    let req = run_ok(&["rotate", "leader", "--exec", "--inline", "--hard-fallback"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.exec"));
    assert_eq!(req.pointer("/params/action").and_then(Value::as_str), Some("exec"));
    assert_eq!(req.pointer("/params/inline").and_then(Value::as_bool), Some(true));
    assert_eq!(req.pointer("/params/hardFallback").and_then(Value::as_bool), Some(true));
    assert!(req.pointer("/params/hard-fallback").is_none(), "{req}");

    let req = run_ok(&[
        "rotate", "leader", "--force", "--engine", "codex", "--model", "m1", "--effort", "high",
        "--profile", "prof1",
    ]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.force"));
    assert_eq!(req.pointer("/params/targetEngine").and_then(Value::as_str), Some("codex"));
    assert_eq!(req.pointer("/params/targetModel").and_then(Value::as_str), Some("m1"));
    assert_eq!(req.pointer("/params/targetEffort").and_then(Value::as_str), Some("high"));
    assert_eq!(req.pointer("/params/targetProfile").and_then(Value::as_str), Some("prof1"));
    assert!(req.pointer("/params/target_engine").is_none(), "{req}");

    // --target-* spellings land on the same target* fields.
    let req = run_ok(&[
        "rotate", "leader", "--complete", "--target-engine", "pi", "--target-model", "m2",
        "--target-effort", "low", "--target-profile", "prof2",
    ]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.complete"));
    assert_eq!(req.pointer("/params/targetEngine").and_then(Value::as_str), Some("pi"));
    assert_eq!(req.pointer("/params/targetModel").and_then(Value::as_str), Some("m2"));
    assert_eq!(req.pointer("/params/targetEffort").and_then(Value::as_str), Some("low"));
    assert_eq!(req.pointer("/params/targetProfile").and_then(Value::as_str), Some("prof2"));

    let req = run_ok(&[
        "rotate", "leader", "--cancel", "--project-root", &proj, "--timeout-ms", "5000",
        "--idempotency-key", "key-1",
    ]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.cancel"));
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));
    assert_eq!(req.get("timeoutMs").and_then(Value::as_i64), Some(5000));
    assert_eq!(req.get("idempotencyKey").and_then(Value::as_str), Some("key-1"));
    assert!(req.pointer("/params/timeoutMs").is_none(), "{req}");

    let req = run_ok(&["rotate", "leader", "--adopt", "--mode", "force", "--dir", &proj]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.adopt"));
    assert_eq!(req.pointer("/params/mode").and_then(Value::as_str), Some("force"));
    assert_eq!(req.pointer("/params/dir").and_then(Value::as_str), Some(proj.as_str()));

    let req = run_ok(&["rotate", "leader", "--search", "kw", "--limit", "5"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.search"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/keyword").and_then(Value::as_str), Some("kw"));
    assert_eq!(req.pointer("/params/query").and_then(Value::as_str), Some("kw"));
    assert_eq!(req.pointer("/params/limit").and_then(Value::as_i64), Some(5));

    // --detached-worker implies --exec (JS rotate.mjs worker re-entry).
    let req = run_ok(&["rotate", "leader", "--detached-worker"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("rotate.exec"));
    assert_eq!(req.pointer("/params/action").and_then(Value::as_str), Some("exec"));
    assert_eq!(req.pointer("/params/detachedWorker").and_then(Value::as_bool), Some(true));

    for spelling in ["--skip-wait", "--skipWait"] {
        let req = run_ok(&["rotate", "leader", "--exec", spelling]);
        assert_eq!(
            req.pointer("/params/skipWait").and_then(Value::as_bool),
            Some(true),
            "{spelling}"
        );
    }

    // --limit range is validated locally (JS: 1..200), no RPC.
    for bad in ["0", "201", "abc"] {
        let before = core.count();
        let out = h.run_env(
            &["rotate", "leader", "--search", "kw", "--limit", bad],
            &[],
            Some(&sock),
        );
        assert_eq!(out.status.code(), Some(2), "--limit {bad}");
        assert_eq!(core.count(), before, "--limit {bad} must not reach the core");
    }

    // --- revive: positional -> name/seat/role, bool extras verbatim ---
    let req = run_ok(&["revive", "leader"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("seat.revive"));
    assert_eq!(req.pointer("/params/name").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/seat").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("leader"));

    let req = run_ok(&["revive", "all", "--recycle", "--force"]);
    assert_eq!(req.pointer("/params/name").and_then(Value::as_str), Some("all"));
    assert_eq!(req.pointer("/params/recycle").and_then(Value::as_bool), Some(true));
    assert_eq!(req.pointer("/params/force").and_then(Value::as_bool), Some(true));

    let req = run_ok(&["revive", "leader", "--workspace-id", "ws1", "--project-root", &proj]);
    assert_eq!(req.pointer("/params/workspaceId").and_then(Value::as_str), Some("ws1"));
    assert!(req.pointer("/params/workspace-id").is_none(), "{req}");
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));

    let req = run_ok(&["revive", "leader", "--name", "n1", "--seat", "s1", "--role", "r1"]);
    assert_eq!(req.pointer("/params/name").and_then(Value::as_str), Some("n1"));
    assert_eq!(req.pointer("/params/seat").and_then(Value::as_str), Some("s1"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("r1"));

    // --- watchdog: subcommand -> method; dir/projectRoot/noInitialTick ---
    let req = run_ok(&["watchdog", "tick"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("watchdog.tick"));
    assert!(req.pointer("/params/dir").is_none(), "{req}");
    assert!(req.pointer("/params/projectRoot").is_none(), "{req}");

    let req = run_ok(&["watchdog", "tick", "--dir", &proj, "--project-root", &proj]);
    assert_eq!(req.pointer("/params/dir").and_then(Value::as_str), Some(proj.as_str()));
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));

    let req = run_ok(&["watchdog", "start", "--no-initial-tick"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("watchdog.start"));
    assert_eq!(req.pointer("/params/noInitialTick").and_then(Value::as_bool), Some(true));
    assert!(req.pointer("/params/no-initial-tick").is_none(), "{req}");

    let req = run_ok(&["watchdog", "start"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("watchdog.start"));
    assert!(req.pointer("/params/noInitialTick").is_none(), "{req}");

    let req = run_ok(&["watchdog", "stop", "--dir", &proj]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("watchdog.stop"));
    assert_eq!(req.pointer("/params/dir").and_then(Value::as_str), Some(proj.as_str()));

    // Legacy bare `--tick` is tolerated and means tick.
    let req = run_ok(&["watchdog", "--tick"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("watchdog.tick"));

    // `--no-initial-tick` is start-only: rejected on tick, no RPC.
    let before = core.count();
    let out = h.run_env(&["watchdog", "tick", "--no-initial-tick"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(core.count(), before);

    // Bare `watchdog` prints help locally (exit 0), no RPC.
    let before = core.count();
    let out = h.run_env(&["watchdog"], &[], Some(&sock));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("watchdog"), "{}", stdout(&out));
    assert_eq!(core.count(), before);

    // --- seat-env: --project-root / --all ---
    let req = run_ok(&["seat-env", "--project-root", &proj]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("seat.env"));
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));
    assert!(req.pointer("/params/all").is_none(), "{req}");

    let req = run_ok(&["seat-env", "--all"]);
    assert_eq!(req.pointer("/params/all").and_then(Value::as_bool), Some(true));
    assert!(req.pointer("/params/projectRoot").is_none(), "{req}");

    let req = run_ok(&["seat-env", "--all", "--project-root", &proj]);
    assert_eq!(req.pointer("/params/all").and_then(Value::as_bool), Some(true));
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));

    // --- mail admin: list + actions (id + mailId double-carried) ---
    let req = run_ok(&["mail", "list"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("mail.admin.list"));
    assert!(req.pointer("/params/projectRoot").is_none(), "{req}");

    let req = run_ok(&["mail", "list", "--project-root", &proj]);
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));

    let req = run_ok(&["mail", "recall", "m1"]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("mail.admin.recall"));
    assert_eq!(req.pointer("/params/action").and_then(Value::as_str), Some("recall"));
    assert_eq!(req.pointer("/params/id").and_then(Value::as_str), Some("m1"));
    assert_eq!(req.pointer("/params/mailId").and_then(Value::as_str), Some("m1"));
    assert!(req.pointer("/params/mail-id").is_none(), "{req}");
    assert!(req.pointer("/params/role").is_none(), "{req}");

    let req = run_ok(&["mail", "retry", "m2", "--role", "leader", "--project-root", &proj]);
    assert_eq!(req.get("method").and_then(Value::as_str), Some("mail.admin.retry"));
    assert_eq!(req.pointer("/params/action").and_then(Value::as_str), Some("retry"));
    assert_eq!(req.pointer("/params/mailId").and_then(Value::as_str), Some("m2"));
    assert_eq!(req.pointer("/params/role").and_then(Value::as_str), Some("leader"));
    assert_eq!(req.pointer("/params/projectRoot").and_then(Value::as_str), Some(proj.as_str()));

    for (sub, id) in [("requeue", "m3"), ("dead", "m4"), ("copied", "m5")] {
        let req = run_ok(&["mail", sub, id]);
        assert_eq!(
            req.get("method").and_then(Value::as_str),
            Some(format!("mail.admin.{sub}").as_str())
        );
        assert_eq!(req.pointer("/params/action").and_then(Value::as_str), Some(sub));
        assert_eq!(req.pointer("/params/mailId").and_then(Value::as_str), Some(id));
    }

    // Extra positional / unsupported --role on list are local errors.
    for bad in [
        vec!["mail", "recall", "m1", "extra"],
        vec!["mail", "list", "--role", "leader"],
    ] {
        let before = core.count();
        let out = h.run_env(&bad, &[], Some(&sock));
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        assert_eq!(core.count(), before, "{bad:?}");
    }
}

#[test]
fn utf16_length_parity_schedule_name_message_and_passwd() {
    // C1414 #11: JS `.length` counts UTF-16 code units. "🔑" is one
    // char but two UTF-16 units, so the boundaries below differ from
    // any char-count implementation.
    let h = Harness::new();
    let core = FakeCore::start(h.root().join("core.sock"), default_handler);
    let sock = core.sock.clone();
    let key = "\u{1f511}";

    let before = core.count();
    let long_name = key.repeat(41); // 41 chars, 82 UTF-16 units > 80
    let out = h.run_env(
        &[
            "schedule", "add", "--name", &long_name, "--to", "leader", "--message", "hi",
            "--daily", "09:30",
        ],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert_eq!(core.count(), before);

    let ok_name = key.repeat(40); // exactly 80 UTF-16 units
    let out = h.run_env(
        &[
            "schedule", "add", "--name", &ok_name, "--to", "leader", "--message", "hi",
            "--daily", "09:30",
        ],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let req = core.requests().last().cloned().expect("schedule request");
    assert_eq!(req.pointer("/params/task/name").and_then(Value::as_str), Some(ok_name.as_str()));

    let before = core.count();
    let long_message = key.repeat(2001); // 4002 UTF-16 units > 4000
    let out = h.run_env(
        &[
            "schedule", "add", "--name", "n", "--to", "leader", "--message", &long_message,
            "--daily", "09:30",
        ],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert_eq!(core.count(), before);

    let ok_message = key.repeat(2000); // exactly 4000 UTF-16 units
    let out = h.run_env(
        &[
            "schedule", "add", "--name", "n", "--to", "leader", "--message", &ok_message,
            "--daily", "09:30",
        ],
        &[],
        Some(&sock),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    // auth passwd: 3 keys = 6 UTF-16 units (accepted), 2 keys = 4 (rejected).
    let auth_bin = h.root().join("codinghub-auth");
    symlink(bin(), &auth_bin).expect("symlink codinghub-auth");
    let three_keys = key.repeat(3);
    let out = h.run_program(&auth_bin, &["passwd", "--password", &three_keys], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let auth_file = h.home.join(".config/codinghub/auth.json");
    let state: Value = serde_json::from_str(&std::fs::read_to_string(&auth_file).expect("auth")).expect("parse");
    let stored = state.get("passwordHash").and_then(Value::as_str).unwrap_or("");
    assert!(codinghub_cli::auth::verify_password(&three_keys, stored));

    let two_keys = key.repeat(2);
    let out = h.run_program(&auth_bin, &["passwd", "--password", &two_keys], &[]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
}
