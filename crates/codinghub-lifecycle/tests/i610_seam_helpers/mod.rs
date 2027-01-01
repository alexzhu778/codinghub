//! Stage 200-C1 helpers: RAII env guard, fake CLI JSON recorder, and seam validator.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());
const MANAGED_ENV_KEYS: &[&str] = &[
    "CODINGHUB_ENGINES_JSON", "XDG_RUNTIME_DIR", "XDG_DATA_HOME", "HC_BIN", "CODINGHUB_BIN", "DBUS_SESSION_BUS_ADDRESS",
];

pub struct EnvRestoreGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(String, Option<String>)>,
}

impl EnvRestoreGuard {
    pub fn isolate(tmp: &Path, engines_json: &Path) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = MANAGED_ENV_KEYS.iter().map(|k| ((*k).to_string(), std::env::var(k).ok())).collect();
        let runtime = tmp.join("xdg-runtime");
        std::fs::create_dir_all(&runtime).expect("runtime dir");
        unsafe {
            std::env::set_var("CODINGHUB_ENGINES_JSON", engines_json);
            std::env::set_var("XDG_RUNTIME_DIR", &runtime);
            std::env::set_var("XDG_DATA_HOME", tmp.join("xdg-data"));
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "disabled:");
            std::env::remove_var("HC_BIN");
            std::env::remove_var("CODINGHUB_BIN");
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RecordedLaunch { pub engine: String, pub argv: Vec<String>, pub env: BTreeMap<String, String>, pub cwd: String }

pub struct FakeCliRig { pub bin_dir: PathBuf, pub shims_dir: PathBuf, pub pid_file: PathBuf }

impl FakeCliRig {
    pub fn new(root: &Path, real_scripts_dir: &Path) -> Self {
        let bin_dir = root.join("fake-bin");
        let shims_dir = root.join("fake-shims");
        std::fs::create_dir_all(&bin_dir).expect("fake-bin");
        std::fs::create_dir_all(&shims_dir).expect("fake-shims");
        let pid_file = root.join("fake-cli-pids.txt");
        let agy_shim = real_scripts_dir.join("agy-shim.sh");
        if agy_shim.is_file() {
            let dst = shims_dir.join("agy");
            std::fs::copy(&agy_shim, &dst).expect("copy agy-shim");
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
        }
        for eng in ["claude", "codex", "agy", "opencode"] {
            let p = bin_dir.join(eng);
            let body = if eng == "codex" { codex_script() } else { generic_script(eng) };
            std::fs::write(&p, body).expect("write fake cli");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        Self { bin_dir, shims_dir, pid_file }
    }

    pub fn run_command(&self, cmd: &str, cwd: &Path, home: &Path, rt: &Path, rec: &Path) -> RecordedLaunch {
        let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let path = format!("{}:{}:{base_path}", self.shims_dir.display(), self.bin_dir.display());
        let out = Command::new("bash")
            .args(["-c", cmd])
            .current_dir(cwd)
            .env("PATH", path)
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", rt)
            .env("FAKE_CLI_RECORD_PATH", rec)
            .env("FAKE_CLI_PIDFILE", &self.pid_file)
            .env("FAKE_CLI_DEPTH", "0")
            .output()
            .expect("spawn bash");
        assert!(out.status.success(), "cmd failed ({:?})\ncmd={cmd}\nstderr={}", out.status, String::from_utf8_lossy(&out.stderr));
        serde_json::from_str(&std::fs::read_to_string(rec).expect("read rec")).expect("json")
    }
}

impl Drop for FakeCliRig {
    fn drop(&mut self) {
        let Ok(raw) = std::fs::read_to_string(&self.pid_file) else { return; };
        let marker = self.pid_file.to_string_lossy();
        for pid in raw.lines().map(str::trim).filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())) {
            let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else { continue; };
            if !String::from_utf8_lossy(&bytes).contains(marker.as_ref()) { continue; }
            let _ = Command::new("kill").args(["-9", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

fn generic_script(eng: &str) -> String {
    format!(
        "#!/usr/bin/env bash\nset -euo pipefail\nD=\"${{FAKE_CLI_DEPTH:-0}}\"; [ \"$D\" -gt 3 ] && exit 98; export FAKE_CLI_DEPTH=$((D+1))\nexec python3 -c 'import json,os,sys; open(os.environ[\"FAKE_CLI_RECORD_PATH\"],\"w\").write(json.dumps({{\"engine\":\"{eng}\",\"argv\":sys.argv[1:],\"env\":dict(os.environ),\"cwd\":os.getcwd()}}))' \"$0\" \"$@\"\n"
    )
}

fn codex_script() -> String {
    concat!(
        "#!/usr/bin/env bash\nset -euo pipefail\n",
        "D=\"${FAKE_CLI_DEPTH:-0}\"; [ \"$D\" -gt 3 ] && exit 98; export FAKE_CLI_DEPTH=$((D+1))\n",
        "if [ \"${1:-}\" = \"app-server\" ]; then\n",
        "  sock=\"\"; shift\n",
        "  while [ \"$#\" -gt 0 ]; do case \"$1\" in --listen) sock=\"${2#unix://}\"; shift 2;; --listen=*) sock=\"${1#--listen=unix://}\"; shift;; *) shift;; esac; done\n",
        "  [ -n \"$sock\" ] || exit 2\n",
        "  exec python3 -c 'import os,signal,socket,sys,time; signal.signal(signal.SIGTERM,lambda *_:sys.exit(0)); p,pf=sys.argv[1],sys.argv[2]; os.makedirs(os.path.dirname(p),exist_ok=True); os.path.exists(p) and os.unlink(p); pf and open(pf,\"a\").write(f\"{os.getpid()}\\n\"); s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.bind(p); s.listen(4); time.sleep(15)' \"$sock\" \"${FAKE_CLI_PIDFILE:-}\"\n",
        "fi\n",
        "exec python3 -c 'import json,os,sys; open(os.environ[\"FAKE_CLI_RECORD_PATH\"],\"w\").write(json.dumps({\"engine\":\"codex\",\"argv\":sys.argv[1:],\"env\":dict(os.environ),\"cwd\":os.getcwd()}))' \"$0\" \"$@\"\n"
    ).to_string()
}

pub fn validate_recorded_launch_seam(path_kind: &str, engine: &str, rec: &RecordedLaunch) -> Result<(), String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut remotes: Vec<String> = Vec::new();
    let args = if rec.argv.len() > 1 { &rec.argv[1..] } else { &[] };
    let dedup_flags = ["--remote", "--resume", "--conversation", "--session", "--model", "--settings"];
    for (i, a) in args.iter().enumerate() {
        for flag in dedup_flags {
            if a == flag {
                *counts.entry(flag).or_insert(0) += 1;
                if flag == "--remote" { if let Some(v) = args.get(i + 1) { remotes.push(v.clone()); } }
            } else if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
                *counts.entry(flag).or_insert(0) += 1;
                if flag == "--remote" { remotes.push(v.to_string()); }
            }
        }
    }
    for flag in dedup_flags {
        if counts.get(flag).copied().unwrap_or(0) > 1 {
            return Err(format!("{path_kind}/{engine}: duplicate {flag}"));
        }
    }
    if engine == "codex" && (remotes.len() != 1 || !remotes[0].contains("codex.sock")) {
        return Err(format!("{path_kind}/codex: expected single temp codex.sock --remote, got {remotes:?}"));
    }
    if engine == "agy" {
        let vf = ["-m", "--model", "-i", "--initial-prompt", "--prompt", "-c", "--config", "-p", "--profile", "--effort", "--approval-mode", "--resume", "--conversation", "--settings"];
        let mut idx = 0;
        while idx < args.len() {
            let a = args[idx].as_str();
            if a == "--" { return if idx + 1 < args.len() { Err(format!("{path_kind}/agy: bare prompt after --")) } else { Ok(()) }; }
            if vf.contains(&a) {
                if idx + 1 >= args.len() { return Err(format!("{path_kind}/agy: missing value for {a}")); }
                idx += 2;
            } else if a.starts_with('-') { idx += 1; } else { return Err(format!("{path_kind}/agy: bare prompt {a}")); }
        }
    }
    if matches!(path_kind, "rotate" | "revive") {
        for k in ["CODINGHUB_PROJECT_ROOT", "CODINGHUB_SEAT_NAME"] {
            if rec.env.get(k).map(String::as_str).unwrap_or("").is_empty() {
                return Err(format!("{path_kind}/{engine}: missing {k}"));
            }
        }
        if engine == "agy" && rec.env.get("CODINGHUB_WATCH_SCRIPT").map(String::as_str).unwrap_or("").is_empty() {
            return Err(format!("{path_kind}/agy: missing CODINGHUB_WATCH_SCRIPT"));
        }
    }
    Ok(())
}

pub fn assert_fail_closed_negative_samples() {
    let base_env = BTreeMap::from([("CODINGHUB_PROJECT_ROOT".into(), "/p".into()), ("CODINGHUB_SEAT_NAME".into(), "leader".into())]);
    let dup = RecordedLaunch { engine: "codex".into(), argv: vec!["codex".into(), "--remote".into(), "unix:///a/codex.sock".into(), "--remote=unix:///b/codex.sock".into()], env: base_env.clone(), cwd: "/p".into() };
    let empty_r = RecordedLaunch { engine: "codex".into(), argv: vec!["codex".into()], env: base_env.clone(), cwd: "/p".into() };
    let other_r = RecordedLaunch { engine: "codex".into(), argv: vec!["codex".into(), "--remote".into(), "unix:///tmp/codinghub-codex-rpc.sock".into()], env: base_env.clone(), cwd: "/p".into() };
    assert!(validate_recorded_launch_seam("rotate", "codex", &dup).is_err() && validate_recorded_launch_seam("rotate", "codex", &empty_r).is_err() && validate_recorded_launch_seam("revive", "codex", &other_r).is_err());
    let mut agy_env = base_env.clone();
    agy_env.insert("CODINGHUB_WATCH_SCRIPT".into(), "/w.sh".into());
    let ok_conv = RecordedLaunch { engine: "agy".into(), argv: vec!["agy".into(), "--dangerously-skip-permissions".into(), "--conversation".into(), "sess-leader".into(), "--settings".into(), "{\"sharedServer\":\"off\"}".into()], env: agy_env.clone(), cwd: "/p".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &ok_conv).is_ok());
    let bare = RecordedLaunch { engine: "agy".into(), argv: vec!["agy".into(), "--conversation".into(), "sess-leader".into(), "开始执行".into()], env: agy_env.clone(), cwd: "/p".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &bare).is_err());
    let dangling = RecordedLaunch { engine: "agy".into(), argv: vec!["agy".into(), "--conversation".into()], env: agy_env, cwd: "/p".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &dangling).is_err());
    let no_watch = RecordedLaunch { engine: "agy".into(), argv: vec!["agy".into()], env: base_env, cwd: "/p".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &no_watch).is_err());
}
