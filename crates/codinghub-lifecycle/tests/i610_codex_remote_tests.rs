//! C1817 / I-610: codex rotate/revive must not inject a duplicate `--remote`
//! when the launch command is wrapped by `codex-pane-launch.sh` (the launcher
//! owns its own app-server endpoint). When no launcher exists the injected
//! `--remote` must stay.
//!
//! All state lives inside `tempfile` dirs; the few process-env levers that
//! `assemble_mail_channel_inject` reads (engines.json + runtime dir) are
//! pointed at temp paths behind a test-wide mutex.

use codinghub_engines::mail_inject::MailInjectPlan;
use codinghub_lifecycle::revive::{
    apply_mail_inject_to_command, heal_member, split_exec_line_tokens, HealContext,
    ReviveMemberObs, RuntimeOverride,
};
use codinghub_lifecycle::rotate::prepare::resolve_rotate_context;
use codinghub_lifecycle::rotate::surgery::{exec_surgery, ExecSurgeryParams};
use codinghub_lifecycle::rotate::{
    DeliverOutcome, HcResult, LogFn, NativeIdLookupOutcome, RotateDeps, RotateTermObs,
    StorageInfo, StopOutcome,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::TerminalObservation;
use codinghub_lifecycle::MailSender;
use codinghub_project::roster::RosterMember;
use codinghub_rpc_types::CoreRpcError;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

mod i610_seam_helpers;
use i610_seam_helpers::{assert_fail_closed_negative_samples, validate_recorded_launch_seam, EnvRestoreGuard, FakeCliRig};

const NEW_ID: &str = "sess-new-9999";

const ROSTER_LEADER_CODEX: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | codex | t-leader | sess-leader | — | — | local | 在岗 | |\n";

fn repo_scripts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts")
}

/// Serialize the tests and point process-env levers at isolated temp paths (RAII restored on Drop).
fn isolate_process_env(tmp: &Path) -> EnvRestoreGuard {
    EnvRestoreGuard::isolate(tmp, &repo_scripts_dir().join("engines.json"))
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

fn member(name: &str, engine: &str, hc_term: &str, native: &str) -> RosterMember {
    RosterMember::new(
        name, name, engine, hc_term, native, "—", "—", "local", "在岗", "",
    )
}

fn try_write_launcher(dir: &Path) -> PathBuf {
    let p = dir.join("codex-pane-launch.sh");
    write_file(&p, "#!/usr/bin/env bash\nexit 0\n");
    p
}

// ---------------------------------------------------------------------------
// §兜底: apply_mail_inject_to_command never duplicates `--remote`
// ---------------------------------------------------------------------------

fn remote_plan(argv: &[&str]) -> MailInjectPlan {
    MailInjectPlan {
        ok: true,
        engine: "codex".into(),
        launch_path: "revive".into(),
        channels: vec!["codex-app-server".into()],
        argv: argv.iter().map(|s| s.to_string()).collect(),
        env: BTreeMap::new(),
        files: Vec::new(),
        strip_flags: Vec::new(),
        restart_argv: Vec::new(),
    }
}

#[test]
fn apply_mail_inject_strips_remote_when_launcher_or_remote_present() {
    let plan_space = remote_plan(&["--remote", "unix:///tmp/injected.sock"]);
    let plan_eq = remote_plan(&["--remote=unix:///tmp/injected-eq.sock"]);

    // ① Launcher wrapped: both --remote <val> and --remote=<val> injected forms drop.
    let launcher_cmd = "env '/opt/ch/scripts/codex-pane-launch.sh' codex --dangerously-bypass-approvals-and-sandbox";
    let out1 = apply_mail_inject_to_command(launcher_cmd, &plan_space);
    assert!(!out1.contains("--remote"), "{out1}");
    assert!(!out1.contains("injected.sock"), "{out1}");
    assert!(out1.contains("codex-pane-launch.sh"), "{out1}");
    let out2 = apply_mail_inject_to_command(launcher_cmd, &plan_eq);
    assert!(!out2.contains("--remote"), "{out2}");
    assert!(!out2.contains("injected-eq.sock"), "{out2}");

    // Launcher token followed by `;` (export/exec prefix form) still matches.
    let launcher_semi = "export PATH=\"$HOME/.local/bin:$PATH\"; exec env '/opt/ch/scripts/codex-pane-launch.sh'; codex";
    let out2b = apply_mail_inject_to_command(launcher_semi, &plan_space);
    assert!(!out2b.contains("injected.sock"), "{out2b}");

    // ② Command already carries --remote / --remote=: injected --remote drops.
    let existing_space = "codex --remote unix:///tmp/existing.sock";
    let out3 = apply_mail_inject_to_command(existing_space, &plan_space);
    assert!(out3.contains("--remote"), "{out3}");
    assert!(out3.contains("existing.sock"), "{out3}");
    assert!(!out3.contains("injected.sock"), "{out3}");
    assert_eq!(out3.matches("--remote").count(), 1, "{out3}");
    let existing_eq = "codex --remote=unix:///tmp/existing-eq.sock";
    let out4 = apply_mail_inject_to_command(existing_eq, &plan_space);
    assert!(out4.contains("--remote=unix:///tmp/existing-eq.sock"), "{out4}");
    assert!(!out4.contains("injected.sock"), "{out4}");
    let out5 = apply_mail_inject_to_command(existing_eq, &plan_eq);
    assert!(!out5.contains("injected-eq.sock"), "{out5}");

    // ③ Plain command without launcher / --remote: injected --remote is kept.
    let plain = "codex --dangerously-bypass-approvals-and-sandbox";
    let out6 = apply_mail_inject_to_command(plain, &plan_space);
    assert!(out6.contains("--remote"), "{out6}");
    assert!(out6.contains("unix:///tmp/injected.sock"), "{out6}");
    let out7 = apply_mail_inject_to_command(plain, &plan_eq);
    assert!(out7.contains("--remote=unix:///tmp/injected-eq.sock"), "{out7}");
}

// ---------------------------------------------------------------------------
// §1 根治 (rotate): exec_surgery end-to-end
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StubMailSender;

impl MailSender for StubMailSender {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "mail-test".to_string(),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

#[derive(Default)]
struct StubTerminalIo;

impl TerminalIo for StubTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen"))
    }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
    fn start_terminal(
        &self,
        _req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome::default())
    }
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
}

type HcArgs = Arc<Mutex<Vec<Vec<String>>>>;

fn obs_old() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: None,
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_654),
        fg_argv: "codex --resume sess-leader".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch1817-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn obs_new() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: Some(json!({ "state": "idle", "app": "codex" })),
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_655),
        fg_argv: "codex".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch1817-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn advancing_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(1_700_000_000_000));
    Arc::new(move || base.fetch_add(1, Ordering::SeqCst))
}

fn surgery_deps(home: &Path) -> (RotateDeps, HcArgs) {
    let calls: HcArgs = Arc::new(Mutex::new(Vec::new()));
    let calls_hc = Arc::clone(&calls);
    let mut deps = RotateDeps::new(Arc::new(StubTerminalIo), Arc::new(StubMailSender));
    let mut env = HashMap::new();
    env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
    env.insert("HOME".to_string(), home.to_string_lossy().to_string());
    env.insert("ROTATE_POLL_MS".to_string(), "1".to_string());
    env.insert(
        "XDG_RUNTIME_DIR".to_string(),
        home.to_string_lossy().to_string(),
    );
    // NOTE: no HC_BIN in env -> mail-inject auto assembly really runs.
    deps.env = env;
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        let mut rec = args.to_vec();
        if rec.first().map(String::as_str) == Some("send") {
            if let Some(cmd) = rec.get(2).and_then(|c| c.trim().strip_prefix("bash '")).and_then(|c| c.strip_suffix('\'')) {
                if let Ok(body) = std::fs::read_to_string(cmd) {
                    let body = body.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("#!")).collect::<Vec<_>>().join("; ");
                    rec[2] = body.strip_prefix("exec ").unwrap_or(&body).to_string();
                }
            }
        }
        calls_hc.lock().expect("calls").push(rec);
        HcResult::ok("")
    }));
    let seq = Arc::new(AtomicUsize::new(0));
    let old_c = obs_old();
    let new_c = obs_new();
    deps.hc_get = Some(Arc::new(move |_term: &str| {
        if seq.fetch_add(1, Ordering::SeqCst) < 2 {
            old_c.clone()
        } else {
            new_c.clone()
        }
    }));
    deps.hc_read = Some(Arc::new(|_term: &str| "› \n\n".to_string()));
    deps.sleep_fn = Some(Arc::new(|_| {}));
    deps.poll_ms_fn = Some(Arc::new(|| 1));
    deps.now_fn = Some(advancing_clock());
    deps.signal_pid = Some(Arc::new(|_, _| false));
    deps.is_pid_alive = Some(Arc::new(|pid: i64, _root: &Path| {
        pid == std::process::id() as i64
    }));
    deps.write_pty = Some(Arc::new(|_, _| {}));
    deps.engine_wait_ms_fn = Some(Arc::new(|| 50));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 50));
    deps.first_sentence_wait_ms = Some(0);
    deps.proc_root = Some(home.join("proc-fake"));
    deps.host_home = Some(home.to_path_buf());
    deps.self_path = Some(home.join("no-such-self-exe"));
    deps.stop_engine = Some(Arc::new(|_term: &str, _fg_pid: Option<i64>| StopOutcome {
        ok: true,
        new_pid: Some(987_655),
        ..Default::default()
    }));
    deps.list_engine_session_ids = Some(Arc::new(|_engine: &str, _ctx| {
        vec!["sess-leader".to_string()]
    }));
    deps.measure_session_storage = Some(Arc::new(|_engine: &str, _ctx| StorageInfo::default()));
    deps.resolve_transcript_path = Some(Arc::new(|_e: &str, _id: &str, _ctx| None));
    deps.lookup_native_id = Some(Arc::new(
        |_engine: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
            NativeIdLookupOutcome {
                native_id: Some(NEW_ID.to_string()),
                how: Some("fake-lookup".to_string()),
            }
        },
    ));
    deps.deliver_system_now = Some(Arc::new(
        |_root: &Path, _role: &str, _text: &str, _opts, _deps| DeliverOutcome {
            ok: true,
            id: Some("m-first".to_string()),
            ..Default::default()
        },
    ));
    deps.registry_path = Some(home.join("projects.json"));
    (deps, calls)
}

fn sent_launch_commands(calls: &HcArgs) -> Vec<String> {
    calls.lock().expect("calls").iter().filter(|a| a.first().map(String::as_str) == Some("send")).map(|a| a.get(2).cloned().unwrap_or_default()).collect()
}

fn run_codex_surgery(dir: &Path, with_launcher: bool) -> (Vec<String>, String) {
    run_engine_surgery(dir, "codex", with_launcher, false)
}

fn run_engine_surgery(dir: &Path, engine: &str, with_launcher: bool, use_real_scripts: bool) -> (Vec<String>, String) {
    let root = dir;
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("home");
    write_file(
        &root.join("ledger").join("roster.md"),
        &ROSTER_LEADER_CODEX.replace("| codex |", &format!("| {engine} |")),
    );
    let (mut deps, calls) = surgery_deps(&home);
    if engine != "codex" {
        let seq = Arc::new(AtomicUsize::new(0));
        let (mut old_c, mut new_c) = (obs_old(), obs_new());
        old_c.fg_argv = format!("{engine} --resume sess-leader");
        new_c.status = Some(json!({ "state": "idle", "app": engine }));
        new_c.fg_argv = engine.to_string();
        deps.hc_get = Some(Arc::new(move |_| if seq.fetch_add(1, Ordering::SeqCst) < 2 { old_c.clone() } else { new_c.clone() }));
        let eng_screen = match engine {
            "agy" => "────────────────────\n> \n────────────────────\n",
            "opencode" => "┃ \n\n",
            _ => "────────────────────\n❯ \n────────────────────\n",
        };
        deps.hc_read = Some(Arc::new(move |_| eng_screen.to_string()));
    }
    if use_real_scripts {
        deps.env.insert("CODINGHUB_DEPLOY_SCRIPTS_DIR".to_string(), repo_scripts_dir().to_string_lossy().to_string());
    } else if with_launcher {
        let scripts = home.join("scripts");
        try_write_launcher(&scripts);
        deps.env.insert("CODINGHUB_DEPLOY_SCRIPTS_DIR".to_string(), scripts.to_string_lossy().to_string());
    }
    write_file(
        &root.join("work/handoffs/leader/.pending-handoff.md"),
        "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n",
    );
    let (roster, member) = resolve_rotate_context(root, "leader").expect("rotate context");
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    let collect: LogFn = Arc::new(move |name: &str, detail: &str| {
        sink.lock().expect("logs").push(format!("{name}: {detail}"));
    });
    let outcome = exec_surgery(
        &ExecSurgeryParams {
            root: root.to_path_buf(), member,
            lock: json!({"phase":"preparing","pid":std::process::id(),"mode":"auto","oldNativeId":"sess-leader","hcTerm":"t-leader","engine":engine,"startedAt":1_700_000_000_000_i64}),
            hard_fallback: false, full_access: true, target: None, mode: Some("M".to_string()),
            roster: Some(roster), resolved_profile: None, detached_worker: false,
        },
        &deps, &collect,
    );
    let logs_text = logs.lock().expect("logs").join("\n");
    assert!(outcome.ok, "{engine} surgery ok={} reason={:?}\n{logs_text}", outcome.ok, outcome.reason);
    (sent_launch_commands(&calls), logs_text)
}

/// Asserts the command is wrapped by `codex-pane-launch.sh` and carries no
/// `--remote`/`--remote=` argument nor the injected endpoint as an argv token.
/// (The env assignment `CODINGHUB_CODEX_APP_SERVER_URL` legitimately keeps
/// pointing at the app-server endpoint, so only argv is checked.)
fn assert_wrapped_without_injected_remote(cmd: &str) {
    assert!(cmd.contains("codex-pane-launch.sh"), "{cmd}");
    assert!(!cmd.contains("--remote"), "injected --remote leaked: {cmd}");
    let tokens = split_exec_line_tokens(cmd);
    let launcher_at = tokens
        .iter()
        .position(|t| t.trim_matches(';').ends_with("codex-pane-launch.sh"))
        .unwrap_or_else(|| panic!("launcher token missing: {cmd}"));
    for tok in &tokens[launcher_at + 1..] {
        let tok = tok.trim_matches(';');
        assert!(
            !tok.starts_with("--remote") && !tok.contains("codinghub-codex-rpc"),
            "injected endpoint reached codex argv: {tok}\n{cmd}"
        );
    }
}

/// Asserts the command is NOT wrapped and keeps the injected `--remote <endpoint>`.
fn assert_unwrapped_with_injected_remote(cmd: &str) {
    assert!(!cmd.contains("codex-pane-launch.sh"), "{cmd}");
    let tokens = split_exec_line_tokens(cmd);
    let remote_at = tokens
        .iter()
        .position(|t| t.trim_matches(';') == "--remote")
        .unwrap_or_else(|| panic!("injected --remote missing: {cmd}"));
    let endpoint = tokens
        .get(remote_at + 1)
        .map(|t| t.trim_matches(';'))
        .unwrap_or_default();
    assert!(
        endpoint.contains("codinghub-codex-rpc"),
        "injected endpoint missing: {endpoint}\n{cmd}"
    );
}

#[test]
fn rotate_codex_wrapped_drops_injected_remote() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _env = isolate_process_env(tmp.path());
    let (cmds, logs) = run_codex_surgery(tmp.path(), true);
    assert!(!cmds.is_empty(), "launch command sent\n{logs}");
    assert_wrapped_without_injected_remote(&cmds[0]);
}

#[test]
fn rotate_codex_unwrapped_keeps_injected_remote() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _env = isolate_process_env(tmp.path());
    let (cmds, logs) = run_codex_surgery(tmp.path(), false);
    assert!(!cmds.is_empty(), "launch command sent\n{logs}");
    assert_unwrapped_with_injected_remote(&cmds[0]);
}

// ---------------------------------------------------------------------------
// §1 根治 (revive): heal_member end-to-end
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HealFakeState {
    calls: Vec<String>,
    new_gets: usize,
}

#[derive(Clone)]
struct HealFakeIo {
    engine: String,
    state: Arc<Mutex<HealFakeState>>,
}

impl HealFakeIo {
    fn for_engine(engine: &str) -> Self {
        Self { engine: engine.to_string(), state: Arc::new(Mutex::new(HealFakeState::default())) }
    }
    fn calls(&self) -> Vec<String> {
        self.state.lock().expect("state").calls.clone()
    }
    fn writes(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter_map(|c| c.strip_prefix("write:a-new:").map(str::to_string))
            .collect()
    }
}

fn idle_shell_snapshot() -> TerminalSnapshot {
    TerminalSnapshot {
        role: "leader".into(),
        name: Some("leader".into()),
        hc_term: "t-leader".into(),
        address: Some("a-new".into()),
        live: true,
        argv: vec!["bash".into()],
        fg_argv: vec!["bash".into()],
        ..Default::default()
    }
}

fn engine_live_snapshot(engine: &str) -> TerminalSnapshot {
    TerminalSnapshot {
        role: "leader".into(),
        name: Some("leader".into()),
        hc_term: "t-leader".into(),
        address: Some("a-new".into()),
        engine: engine.into(),
        live: true,
        state: Some("idle".into()),
        status_app: Some(engine.into()),
        argv: vec![engine.into()],
        fg_argv: vec![engine.into()],
        ..Default::default()
    }
}

impl TerminalIo for HealFakeIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        self.state.lock().expect("state").calls.push("list".into());
        Ok(Vec::new())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let mut st = self.state.lock().expect("state");
        st.calls.push(format!("get:{term}"));
        if term == "a-new" {
            let n = st.new_gets;
            st.new_gets += 1;
            // 1st: heal's idle-shell poll; 2nd: send_shell_command_clean's
            // no-live-agent confirm; 3rd+: startup verification sees codex.
            if n < 2 {
                return Ok(Some(idle_shell_snapshot()));
            }
            return Ok(Some(engine_live_snapshot(&self.engine)));
        }
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen"))
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.state
            .lock()
            .expect("state")
            .calls
            .push(format!("write:{term}:{text}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        self.state
            .lock()
            .expect("state")
            .calls
            .push(format!("start:{}", req.role));
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name: Some("leader".into()),
                hc_term: req.role.clone(),
                address: Some("a-new".into()),
                engine: req.engine.clone().unwrap_or_default(),
                live: true,
                argv: vec!["bash".into()],
                fg_argv: vec!["bash".into()],
                ..Default::default()
            }),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.state
            .lock()
            .expect("state")
            .calls
            .push(format!("stop:{term}"));
        Ok(())
    }
}

fn run_codex_heal(dir: &Path, with_launcher: bool) -> (Vec<String>, codinghub_lifecycle::revive::HealOutcome) {
    run_engine_heal(dir, "codex", with_launcher, false)
}

fn run_engine_heal(dir: &Path, engine: &str, with_launcher: bool, use_real_scripts: bool) -> (Vec<String>, codinghub_lifecycle::revive::HealOutcome) {
    let root = dir.to_path_buf();
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("home");
    write_file(&root.join("ledger").join("roster.md"), &ROSTER_LEADER_CODEX.replace("| codex |", &format!("| {engine} |")));
    let fake = Arc::new(HealFakeIo::for_engine(engine));
    let mut ctx = HealContext::new(fake.clone(), true);
    ctx.root = root.clone();
    ctx.members = vec![member("leader", engine, "t-leader", "sess-leader")];
    ctx.env = Some(HashMap::from([("CODINGHUB_TEST".into(), "1".into()), ("HOME".into(), home.to_string_lossy().to_string()), ("REVIVE_READY_MAX_MS".into(), "200".into())]));
    ctx.home_dir = Some(home.clone());
    ctx.proc_root = root.join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    let root_s = root.to_string_lossy().to_string();
    ctx.native_cwd = Some(Arc::new(move |_, _| Some(root_s.clone())));
    ctx.resolve_runtime = Some(Arc::new(|_, _, _| RuntimeOverride { reason: Some("unreadable".into()), ..Default::default() }));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    if use_real_scripts {
        let launcher = repo_scripts_dir().join("codex-pane-launch.sh");
        ctx.pane_launcher_resolver = Some(Arc::new(move |e: &str| if e == "codex" { Some(launcher.clone()) } else { None }));
    } else if with_launcher {
        let launcher = try_write_launcher(&home.join("scripts"));
        ctx.pane_launcher_resolver = Some(Arc::new(move |_e: &str| Some(launcher.clone())));
    } else {
        ctx.pane_launcher_resolver = Some(Arc::new(|_e: &str| None));
    }
    let obs = ReviveMemberObs {
        member: member("leader", engine, "t-leader", "sess-leader"),
        g: TerminalObservation { error: true, state: Some("dead".into()), ..Default::default() },
        core_seat_state: None, resume_runtime: None,
    };
    let outcome = heal_member(&obs, &ctx).expect("heal runs");
    (fake.writes(), outcome)
}

#[test]
fn revive_codex_wrapped_drops_injected_remote() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _env = isolate_process_env(tmp.path());
    let (writes, outcome) = run_codex_heal(tmp.path(), true);
    assert!(outcome.ok, "{outcome:?}");
    assert!(!writes.is_empty(), "no write captured: {outcome:?}");
    for cmd in &writes {
        assert_wrapped_without_injected_remote(cmd);
    }
}

#[test]
fn revive_codex_unwrapped_keeps_injected_remote() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _env = isolate_process_env(tmp.path());
    let (writes, outcome) = run_codex_heal(tmp.path(), false);
    assert!(outcome.ok, "{outcome:?}");
    assert!(!writes.is_empty(), "no write captured: {outcome:?}");
    for cmd in &writes {
        assert_unwrapped_with_injected_remote(cmd);
    }
}

#[test]
fn launch_seam_matrix() {
    use std::os::unix::fs::PermissionsExt;
    assert_fail_closed_negative_samples();
    let scripts_dir = repo_scripts_dir();
    for engine in ["claude", "codex", "agy", "opencode", "kimi"] {
        for path_kind in ["rotate", "revive"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let _env = isolate_process_env(tmp.path());
            let rig = FakeCliRig::new(tmp.path(), &scripts_dir);
            if engine == "kimi" {
                let p = rig.bin_dir.join("kimi");
                let script = "#!/usr/bin/env bash\nset -euo pipefail\nD=\"${FAKE_CLI_DEPTH:-0}\"; [ \"$D\" -gt 3 ] && exit 98; export FAKE_CLI_DEPTH=$((D+1))\nexec python3 -c 'import json,os,sys; open(os.environ[\"FAKE_CLI_RECORD_PATH\"],\"w\").write(json.dumps({\"engine\":\"kimi\",\"argv\":sys.argv[1:],\"env\":dict(os.environ),\"cwd\":os.getcwd()}))' \"$0\" \"$@\"\n";
                std::fs::write(&p, script).expect("write fake kimi");
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod kimi");
            }
            let cmds = if path_kind == "rotate" {
                run_engine_surgery(tmp.path(), engine, true, true).0
            } else {
                run_engine_heal(tmp.path(), engine, true, true).0
            };
            let launch_cmd = cmds.iter().find(|c| c.contains(engine) || c.contains("codex-pane-launch.sh"))
                .unwrap_or_else(|| panic!("{path_kind}/{engine}: no launch cmd in {cmds:?}"));
            let rec_path = tmp.path().join(format!("{path_kind}-{engine}.json"));
            let rec = rig.run_command(launch_cmd, tmp.path(), &tmp.path().join("home"), &tmp.path().join("xdg-runtime"), &rec_path);
            if engine == "codex" { assert!(launch_cmd.contains("codex-pane-launch.sh"), "{path_kind}/codex must use real launcher: {launch_cmd}"); }
            assert_eq!(rec.engine, engine);
            assert!(!rec.cwd.is_empty());
            validate_recorded_launch_seam(path_kind, engine, &rec)
                .unwrap_or_else(|e| panic!("{path_kind}/{engine} failed: {e}\ncmd={launch_cmd}"));
        }
    }
}
