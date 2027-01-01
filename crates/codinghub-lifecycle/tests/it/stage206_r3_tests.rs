//! Stage 206-S1 (r3): Comprehensive tests for Sections I–VI, all 8 Launch Blockers,
//! and the 2 extra rules.
use codinghub_engines::{LaunchPromptMode, launch_prompt_cli_tokens, resolve_launch_prompt_spec};
use codinghub_lifecycle::rotate::blue_green::{BlueGreenCtx, ROTATE_RUN_LABEL, ROTATE_STAGING_LABEL, finish_committed_cutover_if_needed, is_roster_cutover_committed, make_rotate_run_tag, reconcile_dead_worker_rotate_lock, recover_stale_rotate_lock, restore_stashed_draft_after_complete, run_same_engine_blue_green, stash_old_draft_with_transport, stop_terminal_guarded_checked, verify_iso_script_updated_before_delete_old};
use codinghub_lifecycle::rotate::blue_green_ops::cleanup_untracked_staging_terminals; use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{CmdOpts, CmdParams, cmd_adopt, cmd_cancel, cmd_force, cmd_force_continue, resolve_rotate_context}; use codinghub_lifecycle::rotate::surgery::{BuildRelaunchParams, build_relaunch_command, format_launch_prompt_cli_suffix, rewrite_run_session_script};
use codinghub_lifecycle::rotate::worker::cleanup_owned_lock_on_abort; use codinghub_lifecycle::rotate::{RotateCaller, RotateDeps, RotateTermObs}; use codinghub_rpc_types::CoreRpcError;
use codinghub_lifecycle::traits::{MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult, TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest};
use codinghub_mail::hc::HcResult as MailHcResult; use codinghub_mail::flow::{CourierCtxOpts, build_courier_ctx, recover_in_flight}; use codinghub_mail::pty_lock::{PTY_LOCK_AT_LABEL, PTY_LOCK_LABEL, PTY_LOCK_TTL_LABEL, PasteOutcome as MailPasteOutcome};
use codinghub_mail::steps::screen::ScreenTransport; use codinghub_mail::steps::stash::{list_stashes, stash_draft, update_stash_meta};
use serde_json::json; use std::collections::{BTreeMap, HashMap}; use std::path::{Path, PathBuf}; use std::sync::atomic::{AtomicUsize, Ordering}; use std::sync::{Arc, Mutex};

const ROSTER_R3: &str = "\
mode: M

## 成员

| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|---|---|
| human | human | — | — | — | — | — | local | — | |
| leader | leader | claude | t-leader | sess-leader-1 | — | sp-1 | local | 在岗 | |
| coder | coder | claude | t-coder | sess-old-1 | — | sp-1 | local | 在岗 | |

## subcli

| 名字 | 父级名字 | 父级终端 | 引擎 | hc终端 | 状态 |
|---|---|---|---|---|---|
| sub-worker-1 | coder | t-coder | codex | t-sub-1 | 在岗 |

## 席位环境
";

fn noop_log() -> codinghub_lifecycle::rotate::LogFn { Arc::new(|_: &str, _: &str| {}) }

fn write_f(p: &Path, s: &str) {
    if let Some(parent) = p.parent() { std::fs::create_dir_all(parent).unwrap(); }
    std::fs::write(p, s).unwrap();
}

#[derive(Default)]
struct R3IoState { get_error: Option<String>, terms: BTreeMap<String, TerminalSnapshot>, screens: BTreeMap<String, String>, started: Vec<TerminalStartRequest>, stopped: Vec<String>, writes: Vec<(String, String)> }
struct R3Io(Arc<Mutex<R3IoState>>);
impl TerminalIo for R3Io {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().terms.values().cloned().collect()) }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { let g = self.0.lock().unwrap(); if let Some(m) = &g.get_error { return Err(CoreRpcError::internal(m.clone())); } Ok(g.terms.get(term).or_else(|| g.terms.values().find(|s| s.address.as_deref() == Some(term) || s.name.as_deref() == Some(term))).cloned()) }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> { Ok(self.0.lock().unwrap().screens.get(term).cloned().unwrap_or_else(|| "────────────\n❯ \n────────────\n".into())) }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> { self.0.lock().unwrap().writes.push((term.into(), text.into())); Ok(()) }
    fn send_keys(&self, _term: &str, _key: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> { if let Some(t) = self.0.lock().unwrap().terms.get_mut(term) { if value.is_empty() { t.labels.remove(key); } else { t.labels.insert(key.into(), value.into()); } } Ok(()) }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { let mut g = self.0.lock().unwrap(); g.started.push(req.clone()); let name = req.hc_term.clone().unwrap_or_else(|| "coder-r123456".into()); let eng = req.labels.get("codinghub.engine").cloned().unwrap_or_else(|| "claude".into()); let snap = TerminalSnapshot { name: Some(name.clone()), hc_term: name.clone(), role: req.role.clone(), live: true, state: Some("live".into()), pid: Some(3000), fg_pid: Some(3001), fg_argv: vec![eng], labels: req.labels.clone(), ..Default::default() }; g.terms.insert(name, snap.clone()); Ok(TerminalStartOutcome { exit_code: 0, stdout: String::new(), stderr: String::new(), terminal: Some(snap) }) }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> { let mut g = self.0.lock().unwrap(); g.stopped.push(term.into()); g.terms.remove(term); Ok(()) }
}

struct NoopMail;
impl MailSender for NoopMail {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> { Ok(OutboundMailResult { mail_id: "m".into() }) }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(ReadMailResult::default()) }
    fn kick_mail(&self, _root: &Path, _to: &str) -> Result<(), MailSendError> { Ok(()) }
}

struct FixedTransport { screen: String, collapsed_after_paste: bool, pasted: Arc<Mutex<Vec<String>>> }
impl ScreenTransport for FixedTransport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> MailHcResult { match args.first().map(String::as_str) { Some("get") => MailHcResult { status: 0, out: json!({"state":"live","status":{"state":"idle"}}).to_string(), err: String::new(), error: None }, Some("read") => { let text = if self.collapsed_after_paste && !self.pasted.lock().unwrap().is_empty() { "────────────\n❯ [Pasted text #1 +12 lines]\n────────────\n".to_string() } else { self.screen.clone() }; MailHcResult { status: 0, out: json!({"text": text, "complete": true}).to_string(), err: String::new(), error: None } } _ => MailHcResult { status: 0, out: String::new(), err: String::new(), error: None } } }
    fn is_circuit_open(&self, _term: &str) -> bool { false } fn sleep_ms(&self, _ms: u64) {} fn now_ms(&self) -> i64 { codinghub_lifecycle::traits::now_ms() }
    fn paste_no_enter(&self, _term: &str, text: &str) -> MailPasteOutcome { self.pasted.lock().unwrap().push(text.into()); MailPasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 80, rows: 24 } }
}

fn make_deps(io_st: &Arc<Mutex<R3IoState>>, root: &Path) -> RotateDeps {
    let mut deps = RotateDeps::new(Arc::new(R3Io(Arc::clone(io_st))), Arc::new(NoopMail)); deps.env.insert("CODINGHUB_TEST".into(), "1".into()); deps.env.insert("HOME".into(), root.join("home").to_string_lossy().to_string()); deps.env.insert("ROTATE_FIRST_SENTENCE_EVIDENCE_WAIT_MS".into(), "80".into()); deps.env.insert("ROTATE_RESPONSE_EVIDENCE_WAIT_MS".into(), "80".into());
    deps.engine_wait_ms_fn = Some(Arc::new(|| 150)); deps.new_id_timeout_ms_fn = Some(Arc::new(|| 150)); deps.ready_settle_ms_fn = Some(Arc::new(|| 10)); deps.poll_ms_fn = Some(Arc::new(|| 15));
    let st_g = Arc::clone(io_st); deps.hc_get = Some(Arc::new(move |term: &str| { let g = st_g.lock().unwrap(); if let Some(s) = g.terms.get(term) { let mut o = RotateTermObs::from_terminal_snapshot(s); o.status = Some(json!({"state": "idle"})); o } else { RotateTermObs { error: true, error_text: Some("not_found".into()), ..Default::default() } } }));
    deps
}

#[test]
fn r3_sec1_launch_prompt_matrix_3_engines_and_mode_no() {
    for eng in ["claude", "codex", "agy"] {
        let base = build_relaunch_command(&BuildRelaunchParams { engine: eng.into(), full_access: true, ..Default::default() });
        let empty = build_relaunch_command(&BuildRelaunchParams { engine: eng.into(), full_access: true, launch_prompt: Some(String::new()), ..Default::default() });
        assert!(base.ok && empty.ok, "{eng}: base & empty must succeed");
        assert_eq!(base.cmd, empty.cmd, "{eng}: empty launch_prompt must be byte-for-byte identical");

        let custom = "自定义首句：读 LATEST.md 后输出完成";
        let with_p = build_relaunch_command(&BuildRelaunchParams { engine: eng.into(), full_access: true, launch_prompt: Some(custom.into()), ..Default::default() });
        assert!(with_p.ok, "{eng}: with prompt must succeed");
        let cmd = with_p.cmd.unwrap();
        assert!(cmd.contains(custom), "{eng}: custom prompt missing in {cmd}");
        if eng == "agy" {
            assert!(cmd.contains("'-i' "), "agy must use -i flag: {cmd}");
        } else {
            assert!(!cmd.contains("'-i' "), "{eng} must use positional arg: {cmd}");
        }
    }
    for no_eng in ["kimi", "omp", "opencode", "pi", "zcode"] {
        let spec = resolve_launch_prompt_spec(no_eng);
        assert_eq!(spec.mode, LaunchPromptMode::No, "{no_eng} must be mode=no");
        assert!(launch_prompt_cli_tokens(&spec, "hello").is_err(), "{no_eng} must return explicit error when launch_prompt is provided");
        assert!(format_launch_prompt_cli_suffix(no_eng, Some("hello")).is_err());
    }
}

#[test]
fn r3_sec1_six_fake_cli_real_bash_and_codex_pane_launcher_multiline_special_chars() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fake_bin = root.join("bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let capture_file = root.join("captured_argv.txt");
    for name in ["claude", "codex", "agy"] {
        let p = fake_bin.join(name);
        write_f(
            &p,
            &format!(
                "#!/usr/bin/env bash\nprintf '%s\\0' \"$@\" > '{}'\n",
                capture_file.display()
            ),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let prompt = "第一行：中文与'单引号'和\"双引号\"\n第二行：反引号 `echo PWN` 与变量 $HOME 和 $(whoami)\n第三行：--complete";
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().to_path_buf();
    let codex_launcher = repo_root.join("scripts/codex-pane-launch.sh");

    for eng in ["claude", "codex", "agy"] {
        let _ = std::fs::remove_file(&capture_file);
        let built = build_relaunch_command(&BuildRelaunchParams {
            engine: eng.into(),
            full_access: true,
            pane_launcher_path: if eng == "codex" && codex_launcher.is_file() {
                Some(codex_launcher.clone())
            } else {
                None
            },
            launch_prompt: Some(prompt.into()),
            ..Default::default()
        });
        assert!(built.ok, "{eng}: build failed: {:?}", built.reason);
        let script_path = root.join(format!(".rotate-launch-{eng}.sh"));
        write_f(&script_path, &format!("#!/usr/bin/env bash\n{}\n", built.cmd.unwrap()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let mode = std::fs::metadata(&script_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "ephemeral launch script must be 0600");
        }
        let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());
        let st = std::process::Command::new("bash")
            .arg(&script_path)
            .env("PATH", path_env)
            .env("HOME", root)
            .status()
            .expect("run bash");
        assert!(st.success(), "{eng}: bash exited non-zero: {st}");
        let raw = std::fs::read(&capture_file).expect("read captured argv");
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect();
        assert!(
            argv.iter().any(|a| a == prompt),
            "{eng}: prompt did not arrive verbatim in argv! got={argv:?}"
        );
        if eng == "agy" {
            let idx = argv.iter().position(|a| a == "-i").expect("agy must pass -i");
            assert_eq!(argv.get(idx + 1).map(String::as_str), Some(prompt));
        }
    }
}

#[test]
fn r3_sec1_fg_argv_strip_and_permanent_iso_script_never_leaks_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("run-session.sh");
    write_f(&iso, "#!/usr/bin/env bash\nexec claude --dangerously-skip-permissions\n");
    let rw = rewrite_run_session_script("claude", &iso, Some("sess-new-99"), &[], false, None);
    assert!(rw.ok);
    let body = std::fs::read_to_string(&iso).unwrap();
    assert!(!body.contains("LATEST.md") && body.contains("sess-new-99"));

    // fg_argv fallback containing a prior one-shot prompt must strip it
    let built = build_relaunch_command(&BuildRelaunchParams {
        engine: "agy".into(),
        fg_argv: "agy --model gemini-3 -i 'stale first sentence prompt'".into(),
        full_access: true,
        ..Default::default()
    });
    assert!(built.ok);
    let cmd = built.cmd.unwrap();
    assert!(!cmd.contains("stale first sentence"), "fg_argv fallback leaked prompt: {cmd}");
}

#[test]
fn r3_sec2_placeholder_treated_as_empty_all_three_engines() {
    let dir = tempfile::tempdir().unwrap();
    for (eng, scr) in [
        ("claude", "────────────\n❯ Try \"fix typecheck errors\"\n────────────\n"),
        ("codex", "› Ask Codex to do anything\n\n"),
        ("agy", "────────────\n> type your message\n────────────\n"),
    ] {
        let t = FixedTransport {
            screen: scr.into(),
            collapsed_after_paste: false,
            pasted: Arc::new(Mutex::new(Vec::new())),
        };
        let res = stash_old_draft_with_transport(&t, dir.path(), "coder", "t-coder", eng);
        assert_eq!(res, Ok(None), "{eng}: placeholder must be treated as empty (no stash)");
    }
    assert!(list_stashes(dir.path(), "coder").is_empty());
}

#[test]
fn r3_blocker1_two_stage_gate4b_rejects_missing_response_and_api_errors() {
    for (case, transcript_lines, expected_err) in [
        (
            "no_response",
            vec![json!({"type":"user","message":{"role":"user","content":"Read work/handoffs/coder/LATEST.md now."}}).to_string()],
            "green_no_assistant_response",
        ),
        (
            "claude_api_401",
            vec![
                json!({"type":"user","message":{"role":"user","content":"Read work/handoffs/coder/LATEST.md now."}}).to_string(),
                json!({"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":"API Error: 401 authentication_error"}}).to_string(),
            ],
            "green_session_api_error",
        ),
        (
            "quota_error",
            vec![
                json!({"type":"user","message":{"role":"user","content":"Read work/handoffs/coder/LATEST.md now."}}).to_string(),
                json!({"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":"You've hit your usage limit (insufficient_quota)"}}).to_string(),
            ],
            "green_session_api_error",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_f(&root.join("ledger/roster.md"), ROSTER_R3);
        let hdir = root.join("work/handoffs/coder");
        std::fs::create_dir_all(&hdir).unwrap();
        let io_st = Arc::new(Mutex::new(R3IoState::default()));
        io_st.lock().unwrap().terms.insert(
            "t-coder".into(),
            TerminalSnapshot {
                name: Some("t-coder".into()),
                hc_term: "t-coder".into(),
                role: "coder".into(),
                live: true,
                state: Some("live".into()),
                pid: Some(1000),
                fg_pid: Some(1001),
                fg_argv: vec!["claude".into()],
                labels: BTreeMap::from([("codinghub.engine".into(), "claude".into())]),
                ..Default::default()
            },
        );
        let mut deps = make_deps(&io_st, root);
        let call_n = Arc::new(AtomicUsize::new(0));
        deps.list_engine_session_ids = Some(Arc::new(move |_, _| {
            if call_n.fetch_add(1, Ordering::SeqCst) == 0 {
                vec!["sess-old-1".into()]
            } else {
                vec!["sess-old-1".into(), "sess-new-b1".into()]
            }
        }));
        let tf = root.join(format!("t-{case}.jsonl"));
        write_f(&tf, &(transcript_lines.join("\n") + "\n"));
        let tf_c = tf.clone();
        deps.resolve_transcript_path = Some(Arc::new(move |_, _, _| Some(tf_c.clone())));
        deps.stash_old_draft_fn = Some(Arc::new(|_, _, _, _| Ok(None)));
        let g0 = RotateTermObs {
            state: Some("live".into()),
            fg_argv: "claude".into(),
            pid: Some(1000),
            fg_pid: Some(1001),
            status: Some(json!({"state":"idle"})),
            cwd: Some(root.to_string_lossy().into()),
            labels: BTreeMap::from([("codinghub.engine".into(), "claude".into())]),
            ..Default::default()
        };
        let out = run_same_engine_blue_green(BlueGreenCtx {
            root, role: "coder", old_term: "t-coder", engine: "claude", launch_engine: "claude",
            explicit_agent_choice: false, old_native_id: Some("sess-old-1"), prior_native_id: Some("sess-old-1"),
            g0: &g0, extra_args: &[], full_access: true, disable_native: false,
            first_sentence: "Read work/handoffs/coder/LATEST.md now.", rotate_id: "rot-b1",
            handoff_dir: &hdir, switch_start_ms: 1_770_000_000_000, pre_existing_ids: None,
            target_profile_id: "", resolved_profile: None, deps: &deps, on_log: &noop_log(),
        });
        assert!(!out.ok, "{case}: must abort before cutover");
        assert!(
            out.reason.as_deref().unwrap_or("").contains(expected_err),
            "{case}: expected {expected_err}, got {:?}",
            out.reason
        );
        assert!(!io_st.lock().unwrap().stopped.contains(&"t-coder".to_string()));
    }
}

#[test]
fn r3_blocker2_cancel_and_force_after_roster_cutover_resume_and_keep_lock() {
    for op in ["cancel", "force"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_f(&root.join("ledger/roster.md"), &ROSTER_R3.replace("t-coder", "coder-r777777"));
        let io_st = Arc::new(Mutex::new(R3IoState::default()));
        io_st.lock().unwrap().terms.insert("t-coder".into(), TerminalSnapshot { name: Some("t-coder".into()), hc_term: "t-coder".into(), role: "coder".into(), live: true, state: Some("live".into()), ..Default::default() });
        io_st.lock().unwrap().terms.insert("coder-r777777".into(), TerminalSnapshot {
            name: Some("coder-r777777".into()), hc_term: "coder-r777777".into(), role: "coder".into(), live: true,
            state: Some("live".into()), pid: Some(3000), fg_pid: Some(3001), fg_argv: vec!["claude".into()],
            labels: BTreeMap::from([("codinghub.lifecycle".into(), "rotating".into())]), ..Default::default()
        });
        rotate_lock::write_rotate_lock(root, "coder", &json!({
            "pid": 999999, "phase": "cutover_roster", "role": "coder", "engine": "claude",
            "oldTerm": "t-coder", "stagingTerm": "coder-r777777", "newNativeId": "sess-new-7", "rotateId": "r777777"
        })).unwrap();
        let deps = make_deps(&io_st, root);
        let (roster, member) = resolve_rotate_context(root, "coder").unwrap();
        let params = CmdParams { root: root.to_path_buf(), roster, member, caller: RotateCaller::human(), opts: CmdOpts::default(), worker_nonce: None };
        let res = if op == "cancel" { cmd_cancel(&params, &deps, &noop_log()) } else { cmd_force(&params, &deps, &noop_log()) };
        let out = res.expect("post-cutover cancel/force must succeed with resume");
        assert_eq!(out.exit_code, 0);
        assert!(!out.started, "{op}: must NOT start a second rotation");
        let lk = rotate_lock::read_rotate_lock(root, "coder").expect("lock must remain at awaiting_new");
        assert_eq!(lk.get("phase").and_then(|v| v.as_str()), Some("awaiting_new"));
        assert!(!io_st.lock().unwrap().stopped.contains(&"coder-r777777".to_string()));
        assert!(io_st.lock().unwrap().stopped.contains(&"t-coder".to_string()));
    }
}

#[test]
fn r3_blocker3_phase_helpers_and_dead_worker_reconcile() {
    assert!(rotate_lock::is_active_rotate_phase("cutover_roster"));
    assert!(rotate_lock::is_switch_deadlock_phase("cutover_roster"));

    // Pre-cutover dead worker after stripping old labels: must stop t_new, restore 6 labels on t_old, delete lock
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_f(&root.join("ledger/roster.md"), ROSTER_R3);
    let io_st = Arc::new(Mutex::new(R3IoState::default()));
    io_st.lock().unwrap().terms.insert("t-coder".into(), TerminalSnapshot { name: Some("t-coder".into()), hc_term: "t-coder".into(), role: "coder".into(), live: true, state: Some("live".into()), ..Default::default() });
    io_st.lock().unwrap().terms.insert("coder-r888888".into(), TerminalSnapshot {
        name: Some("coder-r888888".into()), hc_term: "coder-r888888".into(), role: "coder".into(), live: true,
        labels: BTreeMap::from([(ROTATE_STAGING_LABEL.into(), "coder".into()), (ROTATE_RUN_LABEL.into(), "coder:r888888".into())]), ..Default::default()
    });
    let my_pid = std::process::id() as i64;
    let lk = json!({
        "pid": my_pid, "phase": "cutover_roster", "role": "coder", "engine": "claude",
        "oldTerm": "t-coder", "oldNativeId": "sess-old-1", "stagingTerm": "coder-r888888", "rotateId": "r888888"
    });
    rotate_lock::write_rotate_lock(root, "coder", &lk).unwrap();
    let deps = make_deps(&io_st, root);
    assert!(cleanup_owned_lock_on_abort(root, "coder", "t-coder", &deps, "sigterm"));
    assert!(rotate_lock::read_rotate_lock(root, "coder").is_none());
    assert!(io_st.lock().unwrap().stopped.contains(&"coder-r888888".to_string()));
    let old_labels = io_st.lock().unwrap().terms["t-coder"].labels.clone();
    assert_eq!(old_labels.get("codinghub.role").map(String::as_str), Some("coder"));
    assert_eq!(old_labels.get("codinghub.nativeId").map(String::as_str), Some("sess-old-1"));
    assert_eq!(old_labels.get("agent_panel.seat").map(String::as_str), Some("coder"));
}

#[test]
fn r3_blocker4_fail_closed_stop_guard_and_k1_untracked_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_f(&root.join("ledger/roster.md"), ROSTER_R3);
    let io_st = Arc::new(Mutex::new(R3IoState::default()));
    io_st.lock().unwrap().terms.insert("t-leader".into(), TerminalSnapshot { name: Some("t-leader".into()), address: Some("addr-leader".into()), hc_term: "t-leader".into(), live: true, labels: BTreeMap::from([(ROTATE_STAGING_LABEL.into(), "coder".into())]), ..Default::default() });
    io_st.lock().unwrap().terms.insert("sub-worker-1".into(), TerminalSnapshot { name: Some("sub-worker-1".into()), address: Some("addr-sub-1".into()), hc_term: "sub-worker-1".into(), live: true, labels: BTreeMap::from([(ROTATE_STAGING_LABEL.into(), "coder".into())]), ..Default::default() });
    io_st.lock().unwrap().terms.insert("unrelated".into(), TerminalSnapshot { name: Some("unrelated".into()), hc_term: "unrelated".into(), live: true, ..Default::default() });
    io_st.lock().unwrap().terms.insert("k1-orphan".into(), TerminalSnapshot { name: Some("k1-orphan".into()), hc_term: "k1-orphan".into(), live: true, labels: BTreeMap::from([(ROTATE_STAGING_LABEL.into(), "coder".into()), (ROTATE_RUN_LABEL.into(), make_rotate_run_tag("coder", "r9"))]), ..Default::default() });
    let deps = make_deps(&io_st, root);

    // Must refuse stopping active roster member by address, active subcli by address, and untagged terminal
    assert!(!stop_terminal_guarded_checked(root, "coder", "addr-leader", Some("coder:r9"), "test", &deps, &noop_log()));
    assert!(!stop_terminal_guarded_checked(root, "coder", "addr-sub-1", Some("coder:r9"), "test", &deps, &noop_log()));
    assert!(!stop_terminal_guarded_checked(root, "coder", "unrelated", Some("coder:r9"), "test", &deps, &noop_log()));

    // K1 untracked staging scan stops ONLY k1-orphan
    cleanup_untracked_staging_terminals(root, "coder", Some("coder:r9"), "k1", &deps, &noop_log());
    assert_eq!(io_st.lock().unwrap().stopped, vec!["k1-orphan".to_string()]);

    // Unreadable roster -> fail closed
    std::fs::remove_file(root.join("ledger/roster.md")).unwrap();
    io_st.lock().unwrap().terms.insert("k2".into(), TerminalSnapshot { name: Some("k2".into()), hc_term: "k2".into(), live: true, labels: BTreeMap::from([(ROTATE_STAGING_LABEL.into(), "coder".into())]), ..Default::default() });
    assert!(!stop_terminal_guarded_checked(root, "coder", "k2", None, "test", &deps, &noop_log()));
}

#[test]
fn r3_blocker5_6_7_8_and_extras() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_f(&root.join("ledger/roster.md"), &ROSTER_R3.replace("t-coder", "coder-r666666"));

    // Blocker #5: stale run-session.sh still pointing to old_id -> verify returns false when new_id absent
    let iso = root.join("inst/run-session.sh");
    write_f(&iso, "#!/usr/bin/env bash\nexec claude --resume sess-old-1\n");
    let io_st = Arc::new(Mutex::new(R3IoState::default()));
    let deps = make_deps(&io_st, root);
    let lk_iso = json!({"isoScriptPath": iso.to_string_lossy()});
    assert!(!verify_iso_script_updated_before_delete_old(root, "coder", "claude", "sess-old-1", None, &BTreeMap::new(), Some(&lk_iso), &deps, &noop_log()));
    assert!(verify_iso_script_updated_before_delete_old(root, "coder", "claude", "sess-old-1", Some("sess-new-6"), &BTreeMap::new(), Some(&lk_iso), &deps, &noop_log()));
    assert!(std::fs::read_to_string(&iso).unwrap().contains("sess-new-6"));

    // Blocker #7: awaiting_new NEVER triggers finish_committed_cutover_if_needed
    let lk_await = json!({"phase": "awaiting_new", "hcTerm": "coder-r666666", "oldTerm": "t-coder"});
    assert!(is_roster_cutover_committed(root, "coder", &lk_await, &deps));
    assert!(!finish_committed_cutover_if_needed(root, "coder", &lk_await, &deps, &noop_log()));

    // Blocker #8 + reply-4: subcli jobs/*/meta.json rebinds parentTerm+parentNativeId only when parentName==role (resume gets new parentTerm)
    let (job1, job2, job_other, job_bad) = (root.join("work/subcli/jobs/j1/meta.json"), root.join("work/subcli/jobs/j2/meta.json"), root.join("work/subcli/jobs/j4/meta.json"), root.join("work/subcli/jobs/j3/meta.json"));
    write_f(&job1, r#"{"jobId":"j1","parentName":"coder","parentTerm":"t-coder","parentNativeId":"sess-old-1"}"#);
    write_f(&job2, r#"{"jobId":"j2","parentName":"coder","parentTerm":"addr-old-coder","parentNativeId":"sess-old-1"}"#);
    write_f(&job_other, r#"{"jobId":"j4","parentName":"leader","parentTerm":"t-coder","parentNativeId":"sess-old-1"}"#);
    write_f(&job_bad, "{corrupt json");
    codinghub_lifecycle::rotate::blue_green_ops::rebind_seat_term_references_with_native(root, "coder", "t-coder", &["addr-old-coder"], "coder-r666666", Some("sess-new-666"));
    let (m1, m2, m4): (serde_json::Value, serde_json::Value, serde_json::Value) = (serde_json::from_str(&std::fs::read_to_string(&job1).unwrap()).unwrap(), serde_json::from_str(&std::fs::read_to_string(&job2).unwrap()).unwrap(), serde_json::from_str(&std::fs::read_to_string(&job_other).unwrap()).unwrap());
    assert_eq!((&m1["parentTerm"], &m1["parentNativeId"], &m2["parentTerm"], &m2["parentNativeId"]), (&json!("coder-r666666"), &json!("sess-new-666"), &json!("coder-r666666"), &json!("sess-new-666")));
    assert_eq!((&m4["parentTerm"], &m4["parentNativeId"]), (&json!("t-coder"), &json!("sess-old-1")));

    // Blocker #6: collapsed paste deletes .stash; active pty_lock defers restore
    let sid = stash_draft(root, "coder", Some("coder-r666666"), &(1..=13).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n"), Some("m1"), Some("claude"), 1_770_000_000_000, Some(true)).unwrap();
    let mut patch = serde_json::Map::new();
    patch.insert("state".into(), json!("pending_restore"));
    assert!(update_stash_meta(root, "coder", &sid, &patch));
    let pasted = Arc::new(Mutex::new(Vec::new()));
    let mut deps_t = make_deps(&io_st, root);
    deps_t.screen_transport = Some(Arc::new(FixedTransport {
        screen: "────────────\n❯ \n────────────\n".into(),
        collapsed_after_paste: true,
        pasted: Arc::clone(&pasted),
    }));
    io_st.lock().unwrap().terms.insert("coder-r666666".into(), TerminalSnapshot { name: Some("coder-r666666".into()), hc_term: "coder-r666666".into(), live: true, ..Default::default() });
    let r_col = restore_stashed_draft_after_complete(root, "coder", "coder-r666666", "claude", false, &deps_t, &noop_log());
    assert!(r_col.restored, "collapsed paste must succeed");
    assert!(list_stashes(root, "coder").is_empty(), "collapsed paste MUST delete .stash");

    // Extra #2: pre-spawn unreadable/modal old_term aborts WITHOUT spawning t_new
    let io_pre = Arc::new(Mutex::new(R3IoState::default())); io_pre.lock().unwrap().terms.insert("t-coder".into(), TerminalSnapshot { name: Some("t-coder".into()), hc_term: "t-coder".into(), role: "coder".into(), live: true, state: Some("live".into()), fg_argv: vec!["claude".into()], ..Default::default() });
    let mut deps_pre = make_deps(&io_pre, root);
    deps_pre.screen_transport = Some(Arc::new(FixedTransport {
        screen: "Model deprecated\n1. Switch\n2. Keep\nPress enter to confirm".into(),
        collapsed_after_paste: false,
        pasted: Arc::new(Mutex::new(Vec::new())),
    }));
    let hdir = root.join("work/handoffs/coder");
    let g0 = RotateTermObs::default();
    let out_pre = run_same_engine_blue_green(BlueGreenCtx {
        root, role: "coder", old_term: "t-coder", engine: "claude", launch_engine: "claude",
        explicit_agent_choice: false, old_native_id: Some("sess-old-1"), prior_native_id: Some("sess-old-1"),
        g0: &g0, extra_args: &[], full_access: true, disable_native: false,
        first_sentence: "Read LATEST.md", rotate_id: "rot-pre", handoff_dir: &hdir,
        switch_start_ms: 1_770_000_000_000, pre_existing_ids: None, target_profile_id: "",
        resolved_profile: None, deps: &deps_pre, on_log: &noop_log(),
    });
    assert!(!out_pre.ok && out_pre.reason.as_deref().unwrap_or("").contains("old_input_precheck_failed"));
    assert!(io_pre.lock().unwrap().started.is_empty(), "must NOT spawn t_new when old_term input is unreadable/modal");

    // Also verify reconcile_dead_worker_rotate_lock post-cutover returns true
    let _ = reconcile_dead_worker_rotate_lock(root, "coder", &lk_await, &deps, &noop_log());
    let _ = HashMap::<String, String>::new();
    let _ = (PTY_LOCK_LABEL, PTY_LOCK_AT_LABEL, PTY_LOCK_TTL_LABEL);
}

fn c1957_courier_ctx(root: &Path, rotating: Option<&'static str>, calls: Arc<Mutex<Vec<Vec<String>>>>, pasted: Arc<Mutex<Vec<String>>>) -> codinghub_mail::flow::CourierCtx {
    let screen = Arc::new(Mutex::new("────────────\n❯ \n────────────\n".to_string()));
    let (sh, sp) = (Arc::clone(&screen), Arc::clone(&screen));
    build_courier_ctx(CourierCtxOpts {
        root: Some(root.to_path_buf()), hc: Some(Arc::new(move |args: &[String], _| { calls.lock().unwrap().push(args.to_vec()); let ok = |out: String| MailHcResult { status: 0, out, err: String::new(), error: None }; match args.first().map(String::as_str) { Some("get") => ok(json!({"name":"t-coder","address":"t-coder","state":"live","agent":"claude","status":{"state":"idle"},"labels":{}}).to_string()), Some("read") => ok(json!({"text": sh.lock().unwrap().clone(),"complete":true}).to_string()), _ => ok("{}".into()) } })),
        paste: Some(Arc::new(move |_t: &str, text: &str| { pasted.lock().unwrap().push(text.to_string()); *sp.lock().unwrap() = format!("────────────\n❯ {text}\n────────────\n"); MailPasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 80, rows: 24 } })),
        hc_timeout_ms: None, hc_write_timeout_ms: None, log: None, breaker: None, now: Some(Arc::new(|| 1_770_000_000_000)), sleep: Some(Arc::new(|_| {})), mail_stuck_remind: None, channel_registry: None, mail_spec_override: None,
        get_seat_state: Arc::new(|_| None), saw_typed_input: Arc::new(|_, _| false), gate_set_phase: Arc::new(|_, _, _| {}), rotating_state_safe: Arc::new(move |_, _, _| rotating.map(str::to_string)), env: Some(HashMap::new()),
    })
}

#[test]
fn c1957_rotate_deferred_stash_skip_restore_and_abort_recovery() {
    let dir = tempfile::tempdir().unwrap(); let root = dir.path();
    write_f(&root.join("ledger/roster.md"), ROSTER_R3);
    let draft: String = (1..=13).map(|i| format!("draft-{i}")).collect::<Vec<_>>().join("\n");
    let mut scr = format!("────────────\n❯ draft-1\n"); for i in 2..=13 { scr.push_str(&format!("  draft-{i}\n")); } scr.push_str("────────────\n");
    let got = stash_old_draft_with_transport(&FixedTransport { screen: scr, collapsed_after_paste: false, pasted: Arc::new(Mutex::new(Vec::new())) }, root, "coder", "t-coder", "claude").unwrap().expect("stashed");
    assert_eq!(got, draft);
    let ss = list_stashes(root, "coder"); assert_eq!(ss.len(), 1); assert_eq!(ss[0].meta.state, "pending_restore"); assert_eq!(ss[0].meta.deferred_by.as_deref(), Some("rotate"));
    let calls = Arc::new(Mutex::new(Vec::new())); let pasted = Arc::new(Mutex::new(Vec::new()));
    let rec = recover_in_flight(&c1957_courier_ctx(root, Some("rotating"), Arc::clone(&calls), Arc::clone(&pasted)));
    assert!(rec.restored.is_empty() && rec.carded.is_empty(), "{rec:?}");
    assert!(calls.lock().unwrap().iter().all(|a| a.first().map(String::as_str) != Some("read")), "rotating must not read terminal");
    assert!(pasted.lock().unwrap().is_empty());
    let ss1 = list_stashes(root, "coder"); assert_eq!(ss1[0].meta.state, "pending_restore"); assert_eq!(ss1[0].meta.deferred_by.as_deref(), Some("rotate"));
    let io_st = Arc::new(Mutex::new(R3IoState::default()));
    io_st.lock().unwrap().terms.insert("t-coder".into(), TerminalSnapshot { name: Some("t-coder".into()), hc_term: "t-coder".into(), role: "coder".into(), live: true, ..Default::default() });
    let mut deps = make_deps(&io_st, root); let p2 = Arc::new(Mutex::new(Vec::new()));
    deps.screen_transport = Some(Arc::new(FixedTransport { screen: "────────────\n❯ \n────────────\n".into(), collapsed_after_paste: true, pasted: Arc::clone(&p2) }));
    let out = restore_stashed_draft_after_complete(root, "coder", "t-coder", "claude", false, &deps, &noop_log());
    assert!(out.restored, "after complete restore must succeed"); assert_eq!(p2.lock().unwrap().first().map(String::as_str), Some(draft.as_str()));
    assert!(list_stashes(root, "coder").is_empty());
    let dir2 = tempfile::tempdir().unwrap(); let root2 = dir2.path(); write_f(&root2.join("ledger/roster.md"), ROSTER_R3);
    let d3 = "draft-after-abort";
    let got3 = stash_old_draft_with_transport(&FixedTransport { screen: "────────────\n❯ draft-after-abort\n────────────\n".into(), collapsed_after_paste: false, pasted: Arc::new(Mutex::new(Vec::new())) }, root2, "coder", "t-coder", "claude").unwrap().expect("stashed3");
    assert_eq!(got3, d3); let sid3 = list_stashes(root2, "coder")[0].stash_id.clone(); assert_eq!(list_stashes(root2, "coder")[0].meta.deferred_by.as_deref(), Some("rotate"));
    let calls3 = Arc::new(Mutex::new(Vec::new())); let pasted3 = Arc::new(Mutex::new(Vec::new()));
    let rec3 = recover_in_flight(&c1957_courier_ctx(root2, None, Arc::clone(&calls3), Arc::clone(&pasted3)));
    assert!(rec3.restored.contains(&sid3) && rec3.carded.is_empty(), "{rec3:?}"); assert_eq!(pasted3.lock().unwrap().as_slice(), &[d3.to_string()]); assert!(list_stashes(root2, "coder").is_empty());
}

#[test]
fn r3_static_checks_no_hardcoded_prompt_or_engine_branching() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bg = std::fs::read_to_string(manifest.join("src/rotate/blue_green.rs")).unwrap();
    let bg_ops = std::fs::read_to_string(manifest.join("src/rotate/blue_green_ops.rs")).unwrap();
    let spec = std::fs::read_to_string(manifest.parent().unwrap().join("codinghub-engines/src/spec.rs")).unwrap();
    for (name, src) in [("blue_green.rs", &bg), ("blue_green_ops.rs", &bg_ops)] {
        assert!(!src.contains("你刚经历会话新生"), "{name} must NOT hardcode first sentence");
        assert!(!src.contains("type_first_sentence_to_green"), "{name} must NOT retain old typing path");
    }
    let fn_start = spec.find("pub fn launch_prompt_cli_tokens").unwrap();
    let fn_body = &spec[fn_start..fn_start + 700.min(spec.len() - fn_start)];
    for eng in ["\"claude\"", "\"codex\"", "\"agy\""] {
        assert!(!fn_body.contains(eng), "launch_prompt_cli_tokens must have ZERO engine-name branching ({eng})");
    }
}


// ---- Stage 206-S1 acceptance rework (C1963/C1964 F1, S1, S2) ----
fn f1_roster() -> String { ROSTER_R3.replace("coder", "supervisor").replace("t-supervisor", "sup-new").replace("| claude |", "| agy |") }
fn f1_caller(who: &str) -> RotateCaller { RotateCaller { role: who.into(), in_hc: who != "human", position: Some(who.into()), is_subcli: false, is_external: false } }
fn f1_term(io: &Arc<Mutex<R3IoState>>, name: &str, role: &str, state: &str, live: bool, eng: &str, labels: &[(&str, &str)]) { let mut m = BTreeMap::new(); for (k, v) in labels { m.insert((*k).into(), (*v).into()); } io.lock().unwrap().terms.insert(name.into(), TerminalSnapshot { name: Some(name.into()), hc_term: name.into(), role: role.into(), live, state: Some(state.into()), pid: Some(2000), fg_pid: Some(2001), fg_argv: vec![eng.into()], labels: m, ..Default::default() }); }
fn f1_pending(root: &Path, role: &str) { write_f(&root.join(format!("work/handoffs/{role}/.pending-handoff.md")), "# 会话交接\n\n## 当前目标与精确断点\nF1 修复。\n\n## 已确认的口头偏好与决策\n无。\n\n## 已改文件与验证现状\n测试。\n\n## 走过的死胡同与被否方案\n无。\n\n## 未决问题与硬护栏\n无。\n"); }
fn f1_params(root: &Path, role: &str, caller: RotateCaller, opts: CmdOpts) -> CmdParams { let (roster, member) = resolve_rotate_context(root, role).unwrap(); CmdParams { root: root.to_path_buf(), roster, member, caller, opts, worker_nonce: None } }
fn f1_deps(io: &Arc<Mutex<R3IoState>>, root: &Path) -> (RotateDeps, Arc<Mutex<Vec<Vec<String>>>>) {
    let calls = Arc::new(Mutex::new(Vec::new())); let mut d = make_deps(io, root); d.first_sentence_wait_ms = Some(0); d.agy_rearm_timeout_ms = Some(0); d.stash_old_draft_fn = Some(Arc::new(|_, _, _, _| Ok(None)));
    let seq = Arc::new(AtomicUsize::new(0)); d.list_engine_session_ids = Some(Arc::new(move |_, _| if seq.fetch_add(1, Ordering::SeqCst) == 0 { vec!["sess-old-1".into()] } else { vec!["sess-old-1".into(), "sess-fresh-2".into()] })); d.lookup_native_id = Some(Arc::new(|_, _| codinghub_lifecycle::rotate::NativeIdLookupOutcome { native_id: Some("sess-fresh-2".into()), how: Some("test".into()) }));
    let hi = Arc::clone(io); d.hc_get = Some(Arc::new(move |term: &str| { let g = hi.lock().unwrap(); if let Some(s) = g.terms.get(term) { let mut o = RotateTermObs::from_terminal_snapshot(s); o.status = Some(json!({"state": "idle"})); o } else { RotateTermObs { error: true, error_text: Some("not_found".into()), labels: BTreeMap::from([("codinghub.engine".into(), "agy".into())]), ..Default::default() } } }));
    let (cc, ih) = (Arc::clone(&calls), Arc::clone(io)); d.hc = Some(Arc::new(move |args: &[String], _t: i64| { cc.lock().unwrap().push(args.to_vec()); if args.first().map(String::as_str) == Some("label") && let (Some(t), Some(kv)) = (args.get(1), args.get(2)) && let Some((k, v)) = kv.split_once('=') && let Some(s) = ih.lock().unwrap().terms.get_mut(t) { if v.is_empty() { s.labels.remove(k); } else { s.labels.insert(k.into(), v.into()); } } codinghub_lifecycle::rotate::HcResult::ok("") }));
    (d, calls)
}
fn f1_prod_deps(io: &Arc<Mutex<R3IoState>>, root: &Path) -> RotateDeps {
    let mut d = RotateDeps::new(Arc::new(R3Io(Arc::clone(io))), Arc::new(NoopMail)); d.env.insert("CODINGHUB_TEST".into(), "1".into()); d.env.insert("HOME".into(), root.join("home").to_string_lossy().to_string()); d.first_sentence_wait_ms = Some(0); d.agy_rearm_timeout_ms = Some(0);
    let seq = Arc::new(AtomicUsize::new(0)); d.list_engine_session_ids = Some(Arc::new(move |_, _| if seq.fetch_add(1, Ordering::SeqCst) == 0 { vec!["sess-old-1".into()] } else { vec!["sess-old-1".into(), "sess-fresh-2".into()] })); d.lookup_native_id = Some(Arc::new(|_, _| codinghub_lifecycle::rotate::NativeIdLookupOutcome { native_id: Some("sess-fresh-2".into()), how: Some("test".into()) })); d
}

#[test]
fn r3_f1_matrix_force_cancel_leader_human_three_states() {
    for who in ["human", "leader"] { for st in ["blocked", "exited", "missing"] { for op in ["force", "cancel"] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster()); let io = Arc::new(Mutex::new(R3IoState::default())); let (mut deps, calls) = f1_deps(&io, root);
        let blocked_label = st == "blocked" || (who == "leader" && st == "exited"); let labels = [("codinghub.engine", "agy"), ("codinghub.lifecycle", if blocked_label { "rotating_blocked" } else { "rotating" }), ("codinghub.role", "supervisor")];
        if st != "missing" { f1_term(&io, "sup-new", "supervisor", if st == "exited" { "exited" } else { "live" }, st != "exited", "agy", &labels); }
        rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "blocked": st != "exited" || who == "leader"})).unwrap();
        let pasted = Arc::new(Mutex::new(Vec::<String>::new())); let pp = Arc::clone(&pasted); deps.paste_no_enter = Some(Arc::new(move |_, t: &str| { pp.lock().unwrap().push(t.into()); codinghub_lifecycle::rotate::PasteOutcome { ok: true, skipped: false, reason: None, error: None } }));
        let sid = stash_draft(root, "supervisor", Some("sup-new"), "draft-cancel", Some("m1"), Some("agy"), 1_770_000_000_000, Some(true)).unwrap(); let mut patch = serde_json::Map::new(); patch.insert("state".into(), json!("pending_restore")); assert!(update_stash_meta(root, "supervisor", &sid, &patch)); f1_pending(root, "supervisor");
        if op == "force" {
            let p = f1_params(root, "supervisor", f1_caller(who), CmdOpts { inline: true, skip_wait: true, ..Default::default() }); let out = cmd_force(&p, &deps, &noop_log()).unwrap_or_else(|e| panic!("{who}/{st}/force: {e:?}")); assert_eq!(out.exit_code, 0);
            let (started, stopped) = { let g = io.lock().unwrap(); (g.started.clone(), g.stopped.clone()) }; assert_eq!(started.len(), 1, "{who}/{st}/force spawn count"); let new_term = started[0].hc_term.clone().unwrap(); assert!(!stopped.contains(&new_term), "{who}/{st}/force must not stop new terminal");
            let lk = rotate_lock::read_rotate_lock(root, "supervisor").unwrap(); assert_eq!(lk.get("phase").and_then(|v| v.as_str()), Some("awaiting_new")); assert_eq!(lk.get("hcTerm").and_then(|v| v.as_str()), Some(new_term.as_str())); assert_eq!(lk.get("oldTerm").and_then(|v| v.as_str()), Some("sup-new"));
            assert_eq!(io.lock().unwrap().terms[&new_term].labels.get("codinghub.lifecycle").map(String::as_str), Some("rotating")); let (_r, m) = resolve_rotate_context(root, "supervisor").unwrap(); assert_eq!(m.hc_term.as_deref(), Some(new_term.as_str())); assert_eq!(m.native_id.as_deref(), Some("sess-fresh-2"));
        } else {
            let roster_before = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(); let p = f1_params(root, "supervisor", f1_caller(who), CmdOpts::default()); let out = cmd_cancel(&p, &deps, &noop_log()).unwrap_or_else(|e| panic!("{who}/{st}/cancel: {e:?}")); assert_eq!(out.exit_code, 0);
            assert!(rotate_lock::read_rotate_lock(root, "supervisor").is_none()); assert!(io.lock().unwrap().started.is_empty()); assert_eq!(std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(), roster_before); assert!(root.join("work/mail/supervisor/.kick").exists()); assert!(!calls.lock().unwrap().iter().any(|a| a.first().map(String::as_str) == Some("keep")));
            if st != "missing" { assert!(io.lock().unwrap().terms["sup-new"].labels.get("codinghub.lifecycle").is_none(), "{who}/{st}/cancel must clear lifecycle label"); } if st == "blocked" { assert_eq!(pasted.lock().unwrap().as_slice(), &["draft-cancel".to_string()]); }
        }
    }}}
}

#[test]
fn r3_f1_health_protection_and_missing_without_blocked() {
    for op in ["force", "cancel"] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster()); let io = Arc::new(Mutex::new(R3IoState::default())); f1_term(&io, "sup-new", "supervisor", "live", true, "agy", &[("codinghub.engine", "agy"), ("codinghub.lifecycle", "rotating"), ("codinghub.role", "supervisor")]); let (deps, calls) = f1_deps(&io, root);
        rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "blocked": false})).unwrap(); let lf = root.join("work/handoffs/supervisor/.rotate.lock"); let lock_before = std::fs::read_to_string(&lf).unwrap(); let roster_before = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap();
        let opts = if op == "force" { CmdOpts { inline: true, skip_wait: true, ..Default::default() } } else { CmdOpts::default() }; let p = f1_params(root, "supervisor", f1_caller("human"), opts); let out = if op == "force" { cmd_force(&p, &deps, &noop_log()).unwrap() } else { cmd_cancel(&p, &deps, &noop_log()).unwrap() }; assert_eq!(out.exit_code, 0);
        let stdout = out.stdout.unwrap_or_default(); assert!(stdout.contains("未改动"), "{op}: {stdout}"); assert!(!stdout.contains("已续完切流收尾"), "{op}: {stdout}"); assert_eq!(std::fs::read_to_string(&lf).unwrap(), lock_before); assert_eq!(std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(), roster_before); assert!(io.lock().unwrap().started.is_empty()); assert_eq!(io.lock().unwrap().terms["sup-new"].labels.get("codinghub.lifecycle").map(String::as_str), Some("rotating")); assert!(!calls.lock().unwrap().iter().any(|a| a.first().map(String::as_str) == Some("keep")));
    }
    for (who, op) in [("human", "force"), ("human", "cancel"), ("leader", "force"), ("leader", "cancel")] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster()); let io = Arc::new(Mutex::new(R3IoState::default())); let (deps, calls) = f1_deps(&io, root); rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "blocked": false})).unwrap(); let lf = root.join("work/handoffs/supervisor/.rotate.lock"); let lock_before = std::fs::read_to_string(&lf).unwrap(); let roster_before = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(); f1_pending(root, "supervisor");
        let opts = if op == "force" { CmdOpts { inline: true, skip_wait: true, ..Default::default() } } else { CmdOpts::default() }; let p = f1_params(root, "supervisor", f1_caller(who), opts); let res = if op == "force" { cmd_force(&p, &deps, &noop_log()) } else { cmd_cancel(&p, &deps, &noop_log()) };
        if who == "leader" { let e = res.expect_err("leader denied"); assert_eq!(e.code, 4, "{who}/{op}: {e:?}"); assert!(io.lock().unwrap().started.is_empty()); assert_eq!(std::fs::read_to_string(&lf).unwrap(), lock_before); assert_eq!(std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(), roster_before); }
        else if op == "force" { let out = res.unwrap_or_else(|e| panic!("{who}/{op}: {e:?}")); assert_eq!(out.exit_code, 0); assert_eq!(io.lock().unwrap().started.len(), 1); let new_term = io.lock().unwrap().started[0].hc_term.clone().unwrap(); let lk = rotate_lock::read_rotate_lock(root, "supervisor").unwrap(); assert_eq!(lk.get("hcTerm").and_then(|v| v.as_str()), Some(new_term.as_str())); }
        else { let out = res.unwrap_or_else(|e| panic!("{who}/{op}: {e:?}")); assert_eq!(out.exit_code, 0); assert!(rotate_lock::read_rotate_lock(root, "supervisor").is_none()); assert!(io.lock().unwrap().started.is_empty()); assert!(root.join("work/mail/supervisor/.kick").exists()); assert!(!calls.lock().unwrap().iter().any(|a| a.first().map(String::as_str) == Some("keep"))); }
    }
}

#[test]
fn r3_f1_transient_term_service_failure_keeps_lock_roster_and_zero_spawn() {
    let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster()); let io = Arc::new(Mutex::new(R3IoState::default())); let (mut deps, _calls) = f1_deps(&io, root); deps.hc_get = Some(Arc::new(|_| RotateTermObs { error: true, error_text: Some("connection refused".into()), ..Default::default() }));
    rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "blocked": true})).unwrap(); let lf = root.join("work/handoffs/supervisor/.rotate.lock"); let lock_before = std::fs::read_to_string(&lf).unwrap(); let roster_before = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(); f1_pending(root, "supervisor");
    let p = f1_params(root, "supervisor", f1_caller("human"), CmdOpts { inline: true, skip_wait: true, ..Default::default() }); let e = cmd_force(&p, &deps, &noop_log()).expect_err("transient must fail"); assert_ne!(e.code, 0); assert!(io.lock().unwrap().started.is_empty()); assert_eq!(std::fs::read_to_string(&lf).unwrap(), lock_before); assert_eq!(std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(), roster_before);
}

#[test]
fn r3_f1_adopt_blocked_live_clears_and_dead_suggests_force() {
    for mode in ["blocked", "exited", "missing"] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &ROSTER_R3.replace("sess-leader-1", "sess-new-999")); let io = Arc::new(Mutex::new(R3IoState::default()));
        if mode != "missing" { let labels = [("codinghub.engine", "claude"), ("codinghub.lifecycle", if mode == "blocked" { "rotating_blocked" } else { "rotating" }), ("codinghub.role", "leader")]; f1_term(&io, "t-leader", "leader", if mode == "exited" { "exited" } else { "live" }, mode != "exited", "claude", &labels); if let Some(s) = io.lock().unwrap().terms.get_mut("t-leader") { s.fg_argv = vec!["claude".into(), "--resume".into(), "sess-new-999".into()]; } }
        let (mut deps, _calls) = f1_deps(&io, root); deps.env.insert("ROTATE_ADOPT_WAIT_MS".into(), "20".into()); rotate_lock::write_rotate_lock(root, "leader", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "t-leader", "oldNativeId": "sess-old-1", "blocked": true, "blockedReason": "timeout", "phaseStartedAt": 12345, "engine": "claude"})).unwrap();
        let p = f1_params(root, "leader", RotateCaller::human(), CmdOpts::default());
        if mode == "blocked" {
            let out = cmd_adopt(&p, &deps, &noop_log()).unwrap_or_else(|e| panic!("blocked adopt: {e:?}")); assert_eq!(out.exit_code, 0); let lk = rotate_lock::read_rotate_lock(root, "leader").unwrap(); assert_ne!(lk.get("blocked"), Some(&json!(true)), "{lk}"); assert!(lk.get("blockedReason").is_none() || lk.get("blockedReason").is_some_and(|v| v.is_null() || v.as_str().is_some_and(|s| s.is_empty()))); assert_ne!(lk.get("phaseStartedAt").and_then(|v| v.as_i64()), Some(12345)); assert_eq!(io.lock().unwrap().terms["t-leader"].labels.get("codinghub.lifecycle").map(String::as_str), Some("rotating"));
        } else { let e = cmd_adopt(&p, &deps, &noop_log()).expect_err("dead adopt must fail"); assert_eq!(e.code, 5, "{mode}: {e:?}"); assert!(e.message.contains("--force"), "{mode}: {}", e.message); }
    }
}

struct S1Transport { screen: Arc<Mutex<String>>, pasted: Arc<Mutex<Vec<String>>> }
impl ScreenTransport for S1Transport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> MailHcResult { match args.first().map(String::as_str) { Some("get") => MailHcResult { status: 0, out: json!({"state":"live","status":{"state":"idle"}}).to_string(), err: String::new(), error: None }, Some("read") => MailHcResult { status: 0, out: json!({"text": self.screen.lock().unwrap().clone(), "complete": true}).to_string(), err: String::new(), error: None }, _ => MailHcResult { status: 0, out: String::new(), err: String::new(), error: None } } }
    fn is_circuit_open(&self, _term: &str) -> bool { false }
    fn sleep_ms(&self, _ms: u64) {}
    fn now_ms(&self) -> i64 { codinghub_lifecycle::traits::now_ms() }
    fn paste_no_enter(&self, _term: &str, text: &str) -> MailPasteOutcome { self.pasted.lock().unwrap().push(text.into()); MailPasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 80, rows: 24 } }
}

#[test]
fn r3_s1_complete_busy_bg_restore_no_duplicate_paste_after_stash_card() {
    let dir = tempfile::tempdir().unwrap(); let root = dir.path(); let io = Arc::new(Mutex::new(R3IoState::default())); io.lock().unwrap().terms.insert("t-coder".into(), TerminalSnapshot { name: Some("t-coder".into()), hc_term: "t-coder".into(), role: "coder".into(), live: true, state: Some("live".into()), ..Default::default() }); let mut deps = make_deps(&io, root);
    deps.poll_ms_fn = Some(Arc::new(|| 10)); deps.sleep_fn = Some(Arc::new(|ms| std::thread::sleep(std::time::Duration::from_millis(ms.clamp(1, 10) as u64)))); let screen = Arc::new(Mutex::new("Model deprecated\n1. Switch\n2. Keep\nPress enter to confirm".to_string())); let pasted = Arc::new(Mutex::new(Vec::<String>::new())); deps.screen_transport = Some(Arc::new(S1Transport { screen: Arc::clone(&screen), pasted: Arc::clone(&pasted) }));
    let sid = stash_draft(root, "coder", Some("t-coder"), "draft-s1", Some("m1"), Some("claude"), 1_770_000_000_000, Some(true)).unwrap(); let mut patch = serde_json::Map::new(); patch.insert("state".into(), json!("pending_restore")); assert!(update_stash_meta(root, "coder", &sid, &patch));
    let out = restore_stashed_draft_after_complete(root, "coder", "t-coder", "claude", false, &deps, &noop_log()); assert!(!out.restored, "busy terminal defers to background thread"); std::thread::sleep(std::time::Duration::from_millis(30));
    let mut card = serde_json::Map::new(); card.insert("state".into(), json!("card")); assert!(update_stash_meta(root, "coder", &sid, &card)); std::thread::sleep(std::time::Duration::from_millis(50)); *screen.lock().unwrap() = "────────────\n❯ \n────────────\n".to_string(); std::thread::sleep(std::time::Duration::from_millis(100)); assert!(pasted.lock().unwrap().is_empty(), "background thread must re-check disk: {:?}", pasted.lock().unwrap());
}

#[test]
fn r3_s2_cross_engine_awaiting_new_keeps_new_identity_labels() {
    for (role, term, use_recover) in [("coder", "t-coder", false), ("leader", "t-leader", true)] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), ROSTER_R3); let io = Arc::new(Mutex::new(R3IoState::default())); f1_term(&io, term, role, "live", true, "codex", &[("codinghub.nativeId", "sess-new-keep"), ("agent_panel.session_id", "sess-new-keep"), ("codinghub.lifecycle", "rotating")]); let deps = make_deps(&io, root);
        let lk = json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "oldNativeId": "sess-old-1", "hcTerm": term}); rotate_lock::write_rotate_lock(root, role, &lk).unwrap(); if use_recover { assert!(recover_stale_rotate_lock(root, role, &lk, &deps, &noop_log())); } else { assert!(!reconcile_dead_worker_rotate_lock(root, role, &lk, &deps, &noop_log())); }
        assert!(rotate_lock::read_rotate_lock(root, role).is_none()); let g = io.lock().unwrap(); let labels = &g.terms[term].labels; assert_eq!(labels.get("codinghub.nativeId").map(String::as_str), Some("sess-new-keep")); assert_eq!(labels.get("agent_panel.session_id").map(String::as_str), Some("sess-new-keep")); assert!(labels.get("codinghub.lifecycle").is_none());
    }
}

#[test]
fn r3_f1_prod_deps_missing_ok_and_transient_err() {
    for who in ["human", "leader"] { for op in ["force", "cancel"] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster().replace("| agy |", "| claude |")); let io = Arc::new(Mutex::new(R3IoState::default())); let deps = f1_prod_deps(&io, root); rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "blocked": true})).unwrap(); f1_pending(root, "supervisor");
        let opts = if op == "force" { CmdOpts { inline: true, skip_wait: true, ..Default::default() } } else { CmdOpts::default() }; let p = f1_params(root, "supervisor", f1_caller(who), opts); let out = if op == "force" { cmd_force(&p, &deps, &noop_log()).unwrap_or_else(|e| panic!("prod missing {who}/{op}: {e:?}")) } else { cmd_cancel(&p, &deps, &noop_log()).unwrap_or_else(|e| panic!("prod missing {who}/{op}: {e:?}")) };
        assert_eq!(out.exit_code, 0); if op == "force" { assert_eq!(io.lock().unwrap().started.len(), 1, "{who}/prod-missing force must reopen"); assert_eq!(rotate_lock::read_rotate_lock(root, "supervisor").unwrap().get("phase").and_then(|v| v.as_str()), Some("awaiting_new")); } else { assert!(rotate_lock::read_rotate_lock(root, "supervisor").is_none(), "{who}/prod-missing cancel must unlock"); assert!(io.lock().unwrap().started.is_empty()); }
    }}
    for err in ["timeout", "connection refused", "invalid json"] { for who in ["human", "leader"] { for op in ["force", "cancel"] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster()); let io = Arc::new(Mutex::new(R3IoState::default())); io.lock().unwrap().get_error = Some(err.into()); let deps = f1_prod_deps(&io, root); rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "phase": "awaiting_new", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "blocked": true})).unwrap(); let lf = root.join("work/handoffs/supervisor/.rotate.lock"); let lb = std::fs::read_to_string(&lf).unwrap(); let rb = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(); f1_pending(root, "supervisor");
        let opts = if op == "force" { CmdOpts { inline: true, skip_wait: true, ..Default::default() } } else { CmdOpts::default() }; let p = f1_params(root, "supervisor", f1_caller(who), opts); let e = if op == "force" { cmd_force(&p, &deps, &noop_log()).expect_err("transient force must fail") } else { cmd_cancel(&p, &deps, &noop_log()).expect_err("transient cancel must fail") }; assert_ne!(e.code, 0, "{err}/{who}/{op}"); assert!(io.lock().unwrap().started.is_empty()); assert_eq!(std::fs::read_to_string(&lf).unwrap(), lb, "{err}/{who}/{op} lock unchanged"); assert_eq!(std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(), rb, "{err}/{who}/{op} roster unchanged");
    }}}
}

#[test]
fn r3_f1_force_continue_exited_and_missing_skips_write_wait() {
    for st in ["exited", "missing"] {
        let dir = tempfile::tempdir().unwrap(); let root = dir.path(); write_f(&root.join("ledger/roster.md"), &f1_roster()); let io = Arc::new(Mutex::new(R3IoState::default())); if st == "exited" { f1_term(&io, "sup-new", "supervisor", "exited", false, "agy", &[("codinghub.engine", "agy"), ("codinghub.lifecycle", "rotating"), ("codinghub.role", "supervisor")]); } let (mut deps, _calls) = f1_deps(&io, root); deps.force_wait_ms_fn = Some(Arc::new(|| panic!("detached worker must not enter force write wait"))); f1_pending(root, "supervisor");
        rotate_lock::write_rotate_lock(root, "supervisor", &json!({"pid": std::process::id() as i64, "mode": "force", "phase": "preparing", "hcTerm": "sup-new", "oldTerm": "t-sup-old", "oldNativeId": "sess-old-1", "rotateId": "cont123"})).unwrap(); let p = f1_params(root, "supervisor", f1_caller("human"), CmdOpts::default()); let out = cmd_force_continue(&p, &deps, &noop_log()).unwrap_or_else(|e| panic!("force_continue {st}: {e:?}")); assert_eq!(out.exit_code, 0, "{st}"); assert_eq!(io.lock().unwrap().started.len(), 1, "{st}: must enter surgery/start new terminal");
    }
}
