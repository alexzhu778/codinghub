//! Stage 200-C1: Panel real assembly launch seam matrix (4 engines) + Fail-Closed validator tests.
use super::*;
use crate::config::AppConfig;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Deserialize)]
struct PanelRecordedLaunch { engine: String, argv: Vec<String>, env: BTreeMap<String, String>, cwd: String }

struct PanelFakeRig { bin_dir: PathBuf, shims_dir: PathBuf, pid_file: PathBuf }

impl PanelFakeRig {
    fn new(root: &FsPath, scripts_dir: &FsPath) -> Self {
        let bin_dir = root.join("fake-bin");
        let shims_dir = root.join("fake-shims");
        std::fs::create_dir_all(&bin_dir).expect("fake-bin");
        std::fs::create_dir_all(&shims_dir).expect("fake-shims");
        let pid_file = root.join("panel-fake-pids.txt");
        let agy_shim = scripts_dir.join("agy-shim.sh");
        if agy_shim.is_file() {
            let dst = shims_dir.join("agy");
            std::fs::copy(&agy_shim, &dst).expect("copy agy-shim");
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
        }
        for eng in ["claude", "codex", "agy", "opencode", "kimi"] {
            let p = bin_dir.join(eng);
            let script = if eng == "codex" {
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
            } else {
                format!(
                    "#!/usr/bin/env bash\nset -euo pipefail\nD=\"${{FAKE_CLI_DEPTH:-0}}\"; [ \"$D\" -gt 3 ] && exit 98; export FAKE_CLI_DEPTH=$((D+1))\nexec python3 -c 'import json,os,sys; open(os.environ[\"FAKE_CLI_RECORD_PATH\"],\"w\").write(json.dumps({{\"engine\":\"{eng}\",\"argv\":sys.argv[1:],\"env\":dict(os.environ),\"cwd\":os.getcwd()}}))' \"$0\" \"$@\"\n"
                )
            };
            std::fs::write(&p, script).expect("write fake cli");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        Self { bin_dir, shims_dir, pid_file }
    }
}

impl Drop for PanelFakeRig {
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

fn validate_recorded_launch_seam(path_kind: &str, engine: &str, rec: &PanelRecordedLaunch) -> Result<(), String> {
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
    if matches!(path_kind, "rotate" | "revive") && engine == "agy"
        && rec.env.get("CODINGHUB_WATCH_SCRIPT").map(String::as_str).unwrap_or("").is_empty() {
        return Err(format!("{path_kind}/agy: missing CODINGHUB_WATCH_SCRIPT"));
    }
    Ok(())
}

#[tokio::test]
async fn panel_launch_seam_matrix_four_engines() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let scripts_dir = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts");
    let (data_dir, home_dir, cwd, runtime_dir) = (tmp.path().join("data"), tmp.path().join("home"), tmp.path().join("workspace"), tmp.path().join("xdg-runtime"));
    for d in [&data_dir, &home_dir, &cwd, &runtime_dir] { std::fs::create_dir_all(d).expect("mkdir"); }
    std::fs::copy(scripts_dir.join("engines.json"), data_dir.join("engines.json")).expect("engines.json");
    let launcher_dst = data_dir.join("codex-pane-launch.sh");
    std::fs::copy(scripts_dir.join("codex-pane-launch.sh"), &launcher_dst).expect("launcher");
    std::fs::set_permissions(&launcher_dst, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let config = AppConfig::resolve(Some(data_dir), Some(home_dir.clone()), "127.0.0.1".into(), 0, None, vec![]).expect("AppConfig");
    let rig = PanelFakeRig::new(tmp.path(), &scripts_dir);
    let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let combined_path = format!("{}:{}:{base_path}", rig.shims_dir.display(), rig.bin_dir.display());

    for (agent, eng) in [
        (AgentKind::Claude, "claude"),
        (AgentKind::Codex, "codex"),
        (AgentKind::Antigravity, "agy"),
        (AgentKind::Opencode, "opencode"),
        (AgentKind::Kimi, "kimi"),
    ] {
        let seat_name = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}{eng}");
        let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &config, agent,
            crate::sessions::build_launch_argv_from_config(&config, agent, true, &[]).expect("build_launch_argv"),
        );
        let mut host_env: Vec<(String, String)> = Vec::new();
        apply_panel_mail_inject_to_launch_env_list(&config, agent, &seat_name, &cwd, &mut argv, &mut host_env).await;
        let cmd = build_host_default_shell_cmd_with_env(&config.user_home, &cwd, &host_env, &argv);
        let rec_path = tmp.path().join(format!("panel-{eng}.json"));
        let out = Command::new("bash").args(["-c", &cmd]).current_dir(&cwd)
            .env("PATH", &combined_path).env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("FAKE_CLI_RECORD_PATH", &rec_path).env("FAKE_CLI_PIDFILE", &rig.pid_file).env("FAKE_CLI_DEPTH", "0")
            .output().expect("spawn panel cmd");
        assert!(out.status.success(), "panel/{eng} failed ({:?})\ncmd={cmd}\nstderr={}", out.status, String::from_utf8_lossy(&out.stderr));
        let rec: PanelRecordedLaunch = serde_json::from_str(&std::fs::read_to_string(&rec_path).expect("read")).expect("json");
        if eng == "codex" { assert!(cmd.contains("codex-pane-launch.sh"), "panel/codex must use real launcher: {cmd}"); }
        assert_eq!(rec.engine, eng);
        assert!(!rec.cwd.is_empty());
        validate_recorded_launch_seam("panel", eng, &rec).unwrap_or_else(|e| panic!("panel/{eng} failed: {e}\ncmd={cmd}"));
    }
}

#[test]
fn panel_launch_seam_validator_rejects_dirty_samples() {
    let dup = PanelRecordedLaunch { engine: "codex".into(), argv: vec!["codex".into(), "--remote".into(), "unix:///a/codex.sock".into(), "--remote=unix:///b/codex.sock".into()], env: BTreeMap::new(), cwd: "/tmp".into() };
    assert!(validate_recorded_launch_seam("panel", "codex", &dup).is_err());
    let empty_r = PanelRecordedLaunch { engine: "codex".into(), argv: vec!["codex".into()], env: BTreeMap::new(), cwd: "/tmp".into() };
    let other_r = PanelRecordedLaunch { engine: "codex".into(), argv: vec!["codex".into(), "--remote".into(), "unix:///tmp/codinghub-codex-rpc.sock".into()], env: BTreeMap::new(), cwd: "/tmp".into() };
    assert!(validate_recorded_launch_seam("panel", "codex", &empty_r).is_err() && validate_recorded_launch_seam("panel", "codex", &other_r).is_err());
    let agy_env = BTreeMap::from([("CODINGHUB_WATCH_SCRIPT".into(), "/w.sh".into())]);
    let ok_conv = PanelRecordedLaunch { engine: "agy".into(), argv: vec!["agy".into(), "--dangerously-skip-permissions".into(), "--conversation".into(), "sess-leader".into(), "--settings".into(), "{\"sharedServer\":\"off\"}".into()], env: agy_env.clone(), cwd: "/tmp".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &ok_conv).is_ok());
    let bare_after_conv = PanelRecordedLaunch { engine: "agy".into(), argv: vec!["agy".into(), "--conversation".into(), "sess-leader".into(), "裸首句位置参数".into()], env: agy_env.clone(), cwd: "/tmp".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &bare_after_conv).is_err());
    let dup_conv = PanelRecordedLaunch { engine: "agy".into(), argv: vec!["agy".into(), "--conversation".into(), "s1".into(), "--conversation=s2".into()], env: agy_env, cwd: "/tmp".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &dup_conv).is_err());
    let no_watch = PanelRecordedLaunch { engine: "agy".into(), argv: vec!["agy".into()], env: BTreeMap::new(), cwd: "/tmp".into() };
    assert!(validate_recorded_launch_seam("revive", "agy", &no_watch).is_err());
}
