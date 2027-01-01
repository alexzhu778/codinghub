//! C1448 §5: real-`tmux` end-to-end rotate tests.
//!
//! Each case spins up an isolated tmux server (own `-L` socket,
//! `kill-server` cleanup) under `/tmp/ch185/c1448-e2e/<case>/`
//! (0700, removed on drop) with a fake `claude` engine script as
//! the pane foreground process. The rotate library drives the
//! real pane through a tmux-backed `TerminalIo`/`hc` shim:
//! prepare -> exec (stop old, relaunch fresh, capture new id) ->
//! complete; cancel; and launch-failure auto-rollback via
//! `revive::heal_member` over the same gateway.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codinghub_lifecycle::rotate::handoff;
use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_cancel, cmd_complete, cmd_exec, cmd_prepare, resolve_rotate_context,
};
use codinghub_lifecycle::rotate::{
    DeliverOutcome, HcResult, LogFn, NativeIdLookupOutcome, RotateCaller, RotateDeps,
    RotateTermObs, StorageInfo,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;

const OLD_ID: &str = "sess-old-tmux1";
const NEW_ID: &str = "sess-new-tmux-001";
const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

static CASE_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn tmux_available() -> bool {
    std::process::Command::new("tmux")
        .arg("-V")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

/// Shared tmux pane state behind both the `hc` shim closures and
/// the `TerminalIo` gateway implementation.
struct TmuxPane {
    socket: String,
    session: String,
    labels: Arc<Mutex<BTreeMap<String, String>>>,
    engine_marker: String,
}

impl TmuxPane {
    fn run(&self, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn pane_pid(&self) -> Option<i64> {
        self.run(&[
            "display-message",
            "-t",
            &self.session,
            "-p",
            "#{pane_pid}",
        ])
        .and_then(|s| s.parse::<i64>().ok())
    }

    fn pane_cwd(&self) -> Option<String> {
        self.run(&[
            "display-message",
            "-t",
            &self.session,
            "-p",
            "#{pane_current_path}",
        ])
        .filter(|s| !s.is_empty())
    }

    fn capture(&self) -> String {
        self.run(&["capture-pane", "-t", &self.session, "-p", "-J"])
            .unwrap_or_default()
    }

    fn send_literal(&self, text: &str) -> bool {
        self.run(&["send-keys", "-t", &self.session, "-l", text]).is_some()
    }

    fn send_key(&self, key: &str) -> bool {
        self.run(&["send-keys", "-t", &self.session, key]).is_some()
    }

    fn send_line(&self, text: &str) -> bool {
        self.send_literal(text) && self.send_key("Enter")
    }

    fn proc_cmdline(pid: i64) -> String {
        std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
            .map(|s| s.replace('\0', " ").trim().to_string())
            .unwrap_or_default()
    }

    /// (fg_pid, fg_argv, engine_running)
    fn foreground(&self) -> (Option<i64>, String, bool) {
        let Some(pane_pid) = self.pane_pid() else {
            return (None, String::new(), false);
        };
        let pane_cmd = Self::proc_cmdline(pane_pid);
        if pane_cmd.contains(&self.engine_marker) {
            return (Some(pane_pid), pane_cmd, true);
        }
        let descendants =
            codinghub_lifecycle::rotate::surgery::list_descendant_pids(pane_pid, Path::new("/proc"));
        for pid in &descendants {
            let cmdline = Self::proc_cmdline(*pid);
            if cmdline.contains(&self.engine_marker) {
                return (Some(*pid), cmdline, true);
            }
        }
        (Some(pane_pid), pane_cmd, false)
    }

    fn observation(&self) -> RotateTermObs {
        let pane_pid = self.pane_pid();
        let (fg_pid, fg_argv, running) = self.foreground();
        let labels = self.labels.lock().expect("labels").clone();
        RotateTermObs {
            error: pane_pid.is_none(),
            error_text: None,
            state: Some("live".to_string()),
            status: if running {
                Some(serde_json::json!({ "state": "idle", "app": "claude-code" }))
            } else {
                None
            },
            status_app: if running {
                Some("claude-code".to_string())
            } else {
                None
            },
            labels,
            pid: pane_pid,
            fg_pid,
            fg_argv,
            argv: pane_pid
                .map(Self::proc_cmdline)
                .unwrap_or_default(),
            cwd: self.pane_cwd(),
            address: Some(self.session.clone()),
            name: Some(self.session.clone()),
            screen: Some(self.capture()),
        }
    }

    fn snapshot(&self, role: &str, hc_term: &str, root: &Path) -> TerminalSnapshot {
        let obs = self.observation();
        let (fg_pid, fg_argv, running) = self.foreground();
        let _ = obs;
        TerminalSnapshot {
            role: role.to_string(),
            name: Some(self.session.clone()),
            hc_term: hc_term.to_string(),
            address: Some(self.session.clone()),
            engine: "claude".to_string(),
            native_id: None,
            live: true,
            state: Some(if running { "idle" } else { "live" }.to_string()),
            status_app: if running {
                Some("claude-code".to_string())
            } else {
                None
            },
            fg_pid,
            pid: None,
            argv: if running {
                codinghub_engines::tokenize_argv(&fg_argv)
            } else {
                vec!["bash".to_string()]
            },
            fg_argv: codinghub_engines::tokenize_argv(&fg_argv),
            cwd: self.pane_cwd().map(PathBuf::from).or_else(|| Some(root.to_path_buf())),
            labels: self.labels.lock().expect("labels").clone(),
            env: BTreeMap::new(),
        }
    }

    fn hc_call(&self, args: &[String]) -> HcResult {
        let fail = |m: String| HcResult {
            status: 1,
            err: m,
            ..Default::default()
        };
        match args.first().map(|s| s.as_str()) {
            Some("label") => {
                let Some(term) = args.get(1) else {
                    return fail("missing term".to_string());
                };
                let _ = term;
                for a in &args[2..] {
                    if let Some((k, v)) = a.split_once('=') {
                        self.labels
                            .lock()
                            .expect("labels")
                            .insert(k.to_string(), v.to_string());
                    }
                }
                HcResult::ok("")
            }
            Some("send") => {
                let text = args[2..].join(" ");
                if self.send_line(&text) {
                    HcResult::ok("")
                } else {
                    fail("tmux send-keys failed".to_string())
                }
            }
            Some("keys") => {
                for k in &args[2..] {
                    self.send_key(&tmux_key_name(k));
                }
                HcResult::ok("")
            }
            Some("interrupt") => {
                let _ = self.send_key("C-c");
                HcResult::ok("")
            }
            Some("keep") => HcResult::ok(""),
            Some("get") => HcResult::ok(self.observation().fg_argv),
            _ => HcResult::ok(""),
        }
    }
}

fn tmux_key_name(key: &str) -> String {
    match key {
        "ctrl+c" | "C-c" => "C-c".to_string(),
        "enter" | "Enter" => "Enter".to_string(),
        "ctrl+u" | "C-u" => "C-u".to_string(),
        other => other.to_string(),
    }
}

struct TmuxTerminalIo {
    pane: Arc<TmuxPane>,
    green: Arc<Mutex<Option<(String, Arc<TmuxPane>)>>>,
    fake_bin: PathBuf,
    root: PathBuf,
}

impl TmuxTerminalIo {
    fn pane_for(&self, term: &str) -> Arc<TmuxPane> {
        if let Some((ref gn, ref gp)) = *self.green.lock().expect("green") && gn == term { return Arc::clone(gp); }
        Arc::clone(&self.pane)
    }
}

impl TerminalIo for TmuxTerminalIo {
    fn list_terminals(&self, project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        let mut out = vec![self.pane.snapshot("leader", "t-leader", project_root)];
        if let Some((ref gn, ref gp)) = *self.green.lock().expect("green") { out.push(gp.snapshot("leader", gn, project_root)); }
        Ok(out)
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        if term == "t-leader" || term == self.pane.session { return Ok(Some(self.pane.snapshot("leader", "t-leader", &self.root))); }
        if let Some((ref gn, ref gp)) = *self.green.lock().expect("green") && gn == term { return Ok(Some(gp.snapshot("leader", gn, &self.root))); }
        Ok(None)
    }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> { Ok(self.pane_for(term).capture()) }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        let pane = self.pane_for(term);
        let ok = if text.starts_with(" printf '") && !text.ends_with('\n') && !text.ends_with('\r') { pane.send_line(text) } else { pane.send_literal(text) };
        if ok { Ok(()) } else { Err(CoreRpcError::internal("tmux write failed".to_string())) }
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        if self.pane_for(term).send_key(&tmux_key_name(key)) { Ok(()) } else { Err(CoreRpcError::internal("tmux keys failed".to_string())) }
    }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
        self.pane_for(term).labels.lock().expect("labels").insert(key.to_string(), value.to_string());
        Ok(())
    }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        let root = if req.project_root.as_os_str().is_empty() { self.root.clone() } else { req.project_root.clone() };
        let name = req.hc_term.clone().unwrap_or_else(|| "t-green".to_string());
        let gpane = Arc::new(TmuxPane { socket: self.pane.socket.clone(), session: name.clone(), labels: Arc::new(Mutex::new(req.labels.clone())), engine_marker: self.pane.engine_marker.clone() });
        let out = std::process::Command::new("tmux").arg("-L").arg(&self.pane.socket).args(["new-session", "-d", "-s", &name, "-x", "200", "-y", "50", "exec bash --norc -i"]).output().expect("tmux green");
        assert!(out.status.success(), "tmux green failed: {}", String::from_utf8_lossy(&out.stderr));
        let gp_c = Arc::clone(&gpane);
        wait_until(move || gp_c.pane_pid().is_some(), 5_000, "green pane pid");
        let _ = gpane.send_line(&format!("export PATH={}:$PATH", self.fake_bin.display()));
        let snap = gpane.snapshot(req.role.as_str(), &name, &root);
        *self.green.lock().expect("green") = Some((name, gpane));
        Ok(TerminalStartOutcome { terminal: Some(snap), stdout: String::new(), stderr: String::new(), exit_code: 0 })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        let mut g = self.green.lock().expect("green");
        if let Some((ref gn, ref gp)) = *g && gn == term {
            let _ = gp.send_key("C-c");
            let _ = std::process::Command::new("tmux").arg("-L").arg(&self.pane.socket).args(["kill-session", "-t", gn]).status();
            *g = None;
            return Ok(());
        }
        drop(g);
        let _ = self.pane.send_key("C-c");
        Ok(())
    }
}

#[derive(Default)]
struct StubMail;

impl MailSender for StubMail {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "tmux-e2e-mail".to_string(),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

struct Harness {
    root: PathBuf,
    home: PathBuf,
    fake_bin: PathBuf,
    state_file: PathBuf,
    pane: Arc<TmuxPane>,
    _guard_dir: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .arg("-L")
            .arg(&self.pane.socket)
            .args(["kill-server"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self._guard_dir);
    }
}

fn wait_until(mut cond: impl FnMut() -> bool, timeout_ms: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(cond(), "timed out waiting for {what}");
}

fn setup(case: &str, fail_fresh: bool) -> Harness {
    let case_no = CASE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let base_parent = PathBuf::from("/tmp/ch185/c1448-e2e");
    std::fs::create_dir_all(&base_parent).expect("e2e base");
    let _ = std::fs::set_permissions(&base_parent, std::fs::Permissions::from_mode(0o700));
    let root = base_parent.join(format!(
        "{}-{}-{}",
        std::process::id(),
        case_no,
        case
    ));
    std::fs::create_dir_all(&root).expect("case root");
    let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
    let home = root.join("home");
    let fake_bin = root.join("fake-bin");
    std::fs::create_dir_all(&fake_bin).expect("fake bin");
    let state_file = root.join("engine-state").join("current-id");
    // Fake claude engine: writes its session id to the state file,
    // traps INT/TERM, echoes stdin lines.
    let script = format!(
        "#!/bin/bash\nSTATE_FILE='{state}'\nFAIL_FRESH={fail}\nID=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"--resume\" ]; then ID=\"$a\"; fi\n  prev=\"$a\"\ndone\nif [ -z \"$ID\" ] && [ \"$FAIL_FRESH\" = \"1\" ]; then\n  echo \"fake-engine: fresh launch intentionally failing\" >&2\n  exit 42\nfi\nif [ -z \"$ID\" ]; then ID=\"{new_id}\"; fi\nmkdir -p \"$(dirname \"$STATE_FILE\")\"\nprintf '%s' \"$ID\" > \"$STATE_FILE\"\necho \"fake-engine session $ID ready\"\nprintf '────────────────────\n❯ \n────────────────────\n'\ntrap 'exit 0' INT TERM\nwhile IFS= read -r line; do\n  echo \"fake-engine got: $line\"\ndone\n",
        state = state_file.display(),
        fail = if fail_fresh { 1 } else { 0 },
        new_id = NEW_ID,
    );
    let script_path = fake_bin.join("claude");
    write_file(&script_path, &script);
    let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755));
    // Roster with leader on the fake claude, home = temp home (heal
    // native-file probe reads <home>/.claude/projects/...).
    std::fs::create_dir_all(home.join(".claude").join("projects").join("-fake"))
        .expect("claude home");
    write_file(
        &home.join(".claude")
            .join("projects")
            .join("-fake")
            .join(format!("{OLD_ID}.jsonl")),
        "{}\n",
    );
    write_file(
        &root.join("ledger").join("roster.md"),
        &format!(
            "mode: M\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | {OLD_ID} | {home} | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n",
            home = home.display()
        ),
    );
    let socket = format!(
        "codinghub-test-rot-{}-{}",
        std::process::id(),
        case_no
    );
    let session = format!("rot-{case}-{case_no}");
    let pane = Arc::new(TmuxPane {
        socket: socket.clone(),
        session: session.clone(),
        labels: Arc::new(Mutex::new(BTreeMap::new())),
        engine_marker: script_path.to_string_lossy().to_string(),
    });
    // Start an interactive bash pane on the isolated socket.
    let out = std::process::Command::new("tmux")
        .arg("-L")
        .arg(&socket)
        .args([
            "new-session",
            "-d",
            "-s",
            &session,
            "-x",
            "200",
            "-y",
            "50",
            "exec bash --norc -i",
        ])
        .output()
        .expect("tmux new-session");
    assert!(
        out.status.success(),
        "tmux new-session failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pane_clone = Arc::clone(&pane);
    wait_until(
        move || pane_clone.pane_pid().is_some(),
        5_000,
        "tmux pane pid",
    );
    let harness = Harness {
        root: root.clone(),
        home: home.clone(),
        fake_bin: fake_bin.clone(),
        state_file: state_file.clone(),
        pane: Arc::clone(&pane),
        _guard_dir: root.clone(),
    };
    // Launch the OLD fake session.
    let launch = format!(
        "export PATH={bin}:$PATH; {bin}/claude --resume {OLD_ID}",
        bin = fake_bin.display()
    );
    assert!(harness.pane.send_line(&launch), "initial launch typed");
    let state_file_c = state_file.clone();
    wait_until(
        move || {
            std::fs::read_to_string(&state_file_c)
                .map(|s| s.trim() == OLD_ID)
                .unwrap_or(false)
        },
        10_000,
        "old fake engine running",
    );
    harness
}

impl Harness {
    fn state_id(&self) -> String {
        std::fs::read_to_string(&self.state_file)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn env_map(&self) -> HashMap<String, String> {
        HashMap::from([
            ("CODINGHUB_TEST".to_string(), "1".to_string()),
            ("HOME".to_string(), self.home.to_string_lossy().to_string()),
            ("HC_BIN".to_string(), "fake-hc".to_string()),
            (
                "CODINGHUB_PROJECTS_FILE".to_string(),
                self.root.join("projects.json").to_string_lossy().to_string(),
            ),
            (
                "XDG_RUNTIME_DIR".to_string(),
                self.home.to_string_lossy().to_string(),
            ),
            ("ROTATE_POLL_MS".to_string(), "50".to_string()),
            (
                "PATH".to_string(),
                format!(
                    "{}:/usr/local/bin:/usr/bin:/bin",
                    self.fake_bin.display()
                ),
            ),
        ])
    }

    fn deps(&self) -> RotateDeps {
        let green: Arc<Mutex<Option<(String, Arc<TmuxPane>)>>> = Arc::new(Mutex::new(None));
        let terminal_io: Arc<dyn TerminalIo> = Arc::new(TmuxTerminalIo {
            pane: Arc::clone(&self.pane), green: Arc::clone(&green),
            fake_bin: self.fake_bin.clone(), root: self.root.clone(),
        });
        let mut deps = RotateDeps::new(terminal_io, Arc::new(StubMail));
        deps.env = self.env_map();
        let (pane_hc, g_hc) = (Arc::clone(&self.pane), Arc::clone(&green));
        deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
            let t = args.get(1).map(String::as_str).unwrap_or("");
            if let Some((ref gn, ref gp)) = *g_hc.lock().expect("g") && gn == t { return gp.hc_call(args); }
            pane_hc.hc_call(args)
        }));
        let (pane_get, g_get) = (Arc::clone(&self.pane), Arc::clone(&green));
        deps.hc_get = Some(Arc::new(move |term: &str| {
            if let Some((ref gn, ref gp)) = *g_get.lock().expect("g") && gn == term { return gp.observation(); }
            pane_get.observation()
        }));
        let (pane_read, g_read) = (Arc::clone(&self.pane), Arc::clone(&green));
        deps.hc_read = Some(Arc::new(move |term: &str| {
            if let Some((ref gn, ref gp)) = *g_read.lock().expect("g") && gn == term { return gp.capture(); }
            pane_read.capture()
        }));
        deps.rollback_old_session = None; // exercise §4.1 call-site heal wiring
        deps.engine_wait_ms_fn = Some(Arc::new(|| 3_000));
        deps.new_id_timeout_ms_fn = Some(Arc::new(|| 20_000));
        deps.stop_timeout_ms_fn = Some(Arc::new(|| 15_000));
        deps.ready_settle_ms_fn = Some(Arc::new(|| 100));
        deps.null_status_wait_ms_fn = Some(Arc::new(|| 2_000));
        deps.first_sentence_wait_ms = Some(0);
        deps.first_sentence_poll_ms = Some(50);
        deps.poll_ms_fn = Some(Arc::new(|| 50));
        deps.proc_root = Some(PathBuf::from("/proc"));
        deps.host_home = Some(self.home.clone());
        deps.registry_path = Some(self.root.join("projects.json"));
        let state_c = self.state_file.clone();
        deps.list_engine_session_ids = Some(Arc::new(move |_e: &str, _ctx| {
            std::fs::read_to_string(&state_c)
                .map(|s| {
                    let s = s.trim().to_string();
                    if s.is_empty() { Vec::new() } else { vec![s] }
                })
                .unwrap_or_default()
        }));
        deps.measure_session_storage = Some(Arc::new(|_e: &str, _ctx| StorageInfo::default()));
        deps.resolve_transcript_path = Some(Arc::new(|_e: &str, _id: &str, _ctx| None));
        let state_l = self.state_file.clone();
        deps.lookup_native_id = Some(Arc::new(
            move |_e: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
                let id = std::fs::read_to_string(&state_l)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                NativeIdLookupOutcome {
                    native_id: (!id.is_empty()).then_some(id),
                    how: Some("tmux-fake-engine-state".to_string()),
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
        deps.delete_old_session = Some(Arc::new(
            |_engine: &str, _id: &str| codinghub_lifecycle::rotate::PanelDeleteOutcome {
                ok: true,
                reason: None,
                response: None,
            },
        ));
        deps
    }

    fn params(&self, caller: RotateCaller, opts: CmdOpts) -> CmdParams {
        let (roster, member) =
            resolve_rotate_context(&self.root, "leader").expect("resolve leader");
        CmdParams {
            root: self.root.clone(),
            roster,
            member,
            caller,
            opts,
            worker_nonce: None,
        }
    }

    fn self_caller(&self) -> RotateCaller {
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        }
    }
}

#[test]
fn tmux_e2e_full_rotation_prepare_exec_complete() {
    if !tmux_available() {
        eprintln!("tmux not available; skipping tmux e2e");
        return;
    }
    let h = setup("full", false);
    let deps = h.deps();
    // prepare
    let outcome = cmd_prepare(&h.params(h.self_caller(), CmdOpts::default()), &deps, &noop_log())
        .expect("prepare");
    assert_eq!(outcome.exit_code, 0);
    let lock = rotate_lock::read_rotate_lock(&h.root, "leader").expect("lock after prepare");
    assert_eq!(lock.get("phase").and_then(|v| v.as_str()), Some("preparing"));
    let pending = handoff::pending_handoff_path(&h.root, "leader").expect("pending path");
    write_file(&pending, VALID_PENDING);
    // exec (inline in the worker role; the pane does the real work)
    let outcome = cmd_exec(
        &h.params(
            h.self_caller(),
            CmdOpts {
                inline: true,
                ..Default::default()
            },
        ),
        &deps,
        &noop_log(),
    )
    .expect("exec surgery");
    assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID), "captured new id");
    assert_eq!(h.state_id(), NEW_ID, "fresh fake engine wrote new id");
    // Real on-disk artifacts before complete.
    let handoff_dir = handoff::get_handoff_dir(&h.root, "leader").expect("handoff dir");
    let latest = std::fs::read_to_string(handoff_dir.join("LATEST.md")).expect("LATEST.md");
    assert!(
        latest.contains(&format!("new_session_id: '{NEW_ID}'")),
        "LATEST patched with new id:\n{latest}"
    );
    let archive_dir = handoff_dir.join("archive");
    let snapshot_count = std::fs::read_dir(&archive_dir)
        .expect("archive")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with("-handoff.md"))
        .count();
    assert!(snapshot_count >= 1, "archive snapshot written");
    let roster_text = std::fs::read_to_string(h.root.join("ledger/roster.md")).expect("roster");
    assert!(roster_text.contains(NEW_ID), "roster carries new id");
    let lock = rotate_lock::read_rotate_lock(&h.root, "leader").expect("awaiting lock");
    assert_eq!(lock.get("phase").and_then(|v| v.as_str()), Some("awaiting_new"));
    // complete
    let outcome = cmd_complete(&h.params(h.self_caller(), CmdOpts::default()), &deps, &noop_log())
        .expect("complete");
    assert_eq!(outcome.exit_code, 0);
    assert!(
        rotate_lock::read_rotate_lock(&h.root, "leader").is_none(),
        "lock cleaned by complete"
    );
    let (_, post_member) = resolve_rotate_context(&h.root, "leader").expect("post member");
    let new_term = post_member.hc_term.as_deref().expect("new term");
    assert_ne!(new_term, "t-leader", "roster cut over to green terminal");
    let new_snap = deps.terminal_io.get_terminal(new_term).expect("get green").expect("green exists");
    assert_eq!(new_snap.labels.get("codinghub.lifecycle").map(|s| s.as_str()), Some(""), "lifecycle cleared");
    assert_eq!(h.state_id(), NEW_ID, "new engine still running after complete");
    let obs = (deps.hc_get.as_ref().expect("hc_get"))(new_term);
    assert!(obs.fg_argv.contains("claude"), "green pane fg is fake claude: {}", obs.fg_argv);
}

#[test]
fn tmux_e2e_cancel_keeps_old_session_alive() {
    if !tmux_available() {
        eprintln!("tmux not available; skipping tmux e2e");
        return;
    }
    let h = setup("cancel", false);
    let deps = h.deps();
    cmd_prepare(&h.params(h.self_caller(), CmdOpts::default()), &deps, &noop_log())
        .expect("prepare");
    let pending = handoff::pending_handoff_path(&h.root, "leader").expect("pending path");
    write_file(&pending, VALID_PENDING);
    let outcome = cmd_cancel(
        &h.params(RotateCaller::human(), CmdOpts::default()),
        &deps,
        &noop_log(),
    )
    .expect("cancel");
    assert_eq!(outcome.exit_code, 0);
    assert!(
        rotate_lock::read_rotate_lock(&h.root, "leader").is_none(),
        "lock cleaned by cancel"
    );
    assert!(!pending.exists(), "pending removed by cancel");
    let labels = h.pane.labels.lock().expect("labels").clone();
    assert_eq!(
        labels.get("codinghub.lifecycle").map(|s| s.as_str()),
        Some(""),
        "label cleared by cancel"
    );
    // Original session still alive and usable in the pane.
    assert_eq!(h.state_id(), OLD_ID, "old engine state intact");
    let obs = h.pane.observation();
    assert!(
        obs.fg_argv.contains(OLD_ID),
        "old engine still foreground: {}",
        obs.fg_argv
    );
    // And it still responds to input.
    assert!(h.pane.send_line("hello-after-cancel"));
    let pane_c = Arc::clone(&h.pane);
    wait_until(
        move || pane_c.capture().contains("fake-engine got: hello-after-cancel"),
        5_000,
        "old engine echoes input after cancel",
    );
}

#[test]
fn tmux_e2e_launch_failure_auto_revives_old_session() {
    if !tmux_available() {
        eprintln!("tmux not available; skipping tmux e2e");
        return;
    }
    let h = setup("revive", true);
    let deps = h.deps();
    cmd_prepare(&h.params(h.self_caller(), CmdOpts::default()), &deps, &noop_log())
        .expect("prepare");
    let pending = handoff::pending_handoff_path(&h.root, "leader").expect("pending path");
    write_file(&pending, VALID_PENDING);
    let err = cmd_exec(
        &h.params(
            h.self_caller(),
            CmdOpts {
                inline: true,
                ..Default::default()
            },
        ),
        &deps,
        &noop_log(),
    )
    .expect_err("exec must fail (fresh launch fails) but roll back");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(!err.message.is_empty(), "blue-green abort reported: {}", err.message);
    // Handoff draft retained, lock cleared, old session revived.
    assert!(pending.exists(), "pending retained after rollback");
    assert!(
        rotate_lock::read_rotate_lock(&h.root, "leader").is_none(),
        "lock cleared by rollback"
    );
    assert_eq!(h.state_id(), OLD_ID, "heal revived the old native session");
    let obs = h.pane.observation();
    assert!(
        obs.fg_argv.contains(OLD_ID),
        "revived old engine foreground: {}",
        obs.fg_argv
    );
    let roster_text = std::fs::read_to_string(h.root.join("ledger/roster.md")).expect("roster");
    assert!(roster_text.contains(OLD_ID), "roster still on old id");
    assert!(!roster_text.contains(NEW_ID), "roster never switched");
}

// Keep File::create writes in setup from warning about unused import
// in configurations where assertions short-circuit early.
#[allow(dead_code)]
fn _ensure_write_import() {
    let _ = std::io::stdout().flush();
}
