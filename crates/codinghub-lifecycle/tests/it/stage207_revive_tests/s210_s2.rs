//! Stage 210-S2 tests: probe_root_hashes fail-closed/superset, Erratum 7 official & API claude
//! 0-turn online->post-kill revive, I-651 S-3 / Erratum 5 new-terminal trust-block roster write-back,
//! and I-651 S-5 / Erratum 6 pre-stop early-exit handoff snapshot byte-for-byte restoration.

use super::*;
use codinghub_lifecycle::revive::HealOutcome;
use codinghub_lifecycle::rotate::prepare::resolve_rotate_context;
use codinghub_lifecycle::rotate::surgery::{exec_surgery, ExecSurgeryParams};
use codinghub_lifecycle::rotate::{RotateDeps, RotateTermObs, WorkerSignalController};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CreatedTermIo {
    name: Option<String>,
    starts: Arc<AtomicUsize>,
    writes: Arc<Mutex<Vec<String>>>,
}

impl TerminalIo for CreatedTermIo {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _hc_term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name: self.name.clone(),
                hc_term: self.name.clone().unwrap_or_else(|| "t-addr".into()),
                address: Some("t-addr".into()),
                engine: req.engine.clone().unwrap_or_default(),
                live: true,
                ..Default::default()
            }),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, _hc_term: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn write_terminal(&self, _hc_term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes.lock().unwrap().push(text.to_string());
        Ok(())
    }
    fn read_terminal(&self, _hc_term: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
}

fn claude_roster(term: &str, sid: &str, seat_env_dir: Option<&str>) -> String {
    let base = format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | claude | {term} | {sid} | — | — | local | 在岗 | |\n"
    );
    match seat_env_dir {
        Some(dir) => format!("{base}\n## 席位环境\n\n| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |\n|---|---|---|---|---|\n| dev | claude | {sid} | {dir} | — |\n"),
        None => base,
    }
}

fn read_dev_member(root: &Path, env: &HashMap<String, String>) -> RosterMember {
    let text = fs::read_to_string(root.join("ledger/roster.md")).expect("read roster.md");
    roster::parse_roster_content_with_env(&text, &roster::ParseRosterOptions::default(), env)
        .members
        .into_iter()
        .find(|m| m.role == "dev")
        .expect("dev member")
}

fn run_online_then_kill_claude(api_account: bool) -> HealOutcome {
    let tmp = TempDir::new().unwrap();
    let ledger = tmp.path().join("ledger");
    fs::create_dir_all(&ledger).unwrap();
    let api_dir = tmp.path().join("api-acc");
    let seat_env = api_account.then(|| "~/api-acc");
    if api_account { fs::create_dir_all(&api_dir).unwrap(); }
    let sid = if api_account { "sid-api-0turn" } else { "sid-off-0turn" };
    fs::write(ledger.join("roster.md"), claude_roster("t-old", sid, seat_env)).unwrap();

    let proc_root = tmp.path().join("proc");
    let proc_env = if api_account {
        format!("HOME={}\0CLAUDE_CONFIG_DIR={}\0", tmp.path().to_string_lossy(), api_dir.to_string_lossy())
    } else {
        format!("HOME={}\0", tmp.path().to_string_lossy())
    };
    write_proc_environ(&proc_root, 77, proc_env.as_bytes());

    let env = reuse_env(tmp.path());
    let online_obs = ReviveMemberObs {
        member: RosterMember::new("dev", "dev", "claude", "t-old", sid, "—", "—", "local", "在岗", ""),
        g: TerminalObservation { state: Some("live".into()), status_present: true, status_state: Some("idle".into()), pid: Some(77), ..Default::default() },
        ..Default::default()
    };
    let opts = NeedsHealOptions { now_ms: Some(1000), env: Some(env.clone()), proc_root: Some(proc_root.clone()), ..Default::default() };
    assert!(!needs_heal(&online_obs, Some(tmp.path()), &opts));
    let rec = read_presence_map(tmp.path()).remove("dev").expect("online presence recorded");
    assert!(!rec.transcript_seen && rec.checked_alive_absent);

    let writes = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(FakeTerminalIo::new(writes, Vec::new()));
    let mut ctx = HealContext::new(io, false);
    ctx.root = tmp.path().to_path_buf();
    ctx.env = Some(env.clone());
    ctx.proc_root = proc_root;
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.get_terminal = Some(Arc::new(|_| Some(idle_shell_obs())));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| false));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
    ctx.on_respawn_notify = Some(Arc::new(|_, _, _| {}));

    let dead_obs = reuse_obs("claude", sid);
    let out = heal_member(&dead_obs, &ctx).expect("heal_member");
    if out.ok {
        assert_eq!(read_dev_member(tmp.path(), &env).native_id.as_deref(), Some("?"));
    }
    out
}

#[test]
fn s210_s2_zero_turn_official_and_api_claude_revive_after_kill() {
    let off = run_online_then_kill_claude(false);
    assert!(off.ok, "official claude 0-turn revive failed: {off:?}");
    let api = run_online_then_kill_claude(true);
    assert!(api.ok, "api claude 0-turn revive failed: {api:?}");
}

fn run_new_term_case(created_name: Option<&str>, trust_blocked: bool) -> (HealOutcome, RosterMember, usize, usize) {
    let tmp = TempDir::new().unwrap();
    let ledger = tmp.path().join("ledger");
    fs::create_dir_all(&ledger).unwrap();
    fs::write(ledger.join("roster.md"), claude_roster("t-old", "sid-keep", None)).unwrap();
    let env = reuse_env(tmp.path());
    let starts = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(CreatedTermIo { name: created_name.map(str::to_string), starts: starts.clone(), writes });
    let mut ctx = HealContext::new(io, false);
    ctx.root = tmp.path().to_path_buf();
    ctx.env = Some(env.clone());
    ctx.proc_root = tmp.path().join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = calls.clone();
    ctx.get_terminal = Some(Arc::new(move |_| {
        let n = calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            Some(idle_shell_obs())
        } else if trust_blocked {
            Some(live_obs(true, Some("blocked"), "Trust this folder?", "claude"))
        } else {
            Some(live_obs(true, Some("idle"), "", "claude"))
        }
    }));
    let notifies = Arc::new(AtomicUsize::new(0));
    let notifies_cb = notifies.clone();
    ctx.on_respawn_notify = Some(Arc::new(move |_, _, _| { notifies_cb.fetch_add(1, Ordering::SeqCst); }));
    let obs = reuse_obs("claude", "sid-keep");
    let out = heal_member(&obs, &ctx).expect("heal_member");
    let dev = read_dev_member(tmp.path(), &env);
    (out, dev, starts.load(Ordering::SeqCst), notifies.load(Ordering::SeqCst))
}

#[test]
fn s210_s2_new_terminal_trust_block_writes_real_name_only_and_keeps_native_id() {
    let (out, dev, starts, notifies) = run_new_term_case(Some("t-created"), true);
    assert!(!out.ok && out.reason == BLOCKED_DIR_TRUST_REASON, "{out:?}");
    assert_eq!(starts, 1);
    assert_eq!(notifies, 0, "trust block must not notify respawn");
    assert_eq!(dev.hc_term.as_deref(), Some("t-created"), "real created terminal must be written to roster");
    assert_eq!(dev.native_id.as_deref(), Some("sid-keep"), "trust block must not reset native_id");

    // When trust-blocked and no terminal name was actually created, roster hc_term MUST NOT be overwritten with new_name.
    let (out2, dev2, _, notifies2) = run_new_term_case(None, true);
    assert!(!out2.ok && out2.reason == BLOCKED_DIR_TRUST_REASON, "{out2:?}");
    assert_eq!(notifies2, 0);
    assert_eq!(dev2.hc_term.as_deref(), Some("t-old"), "must not write planned new_name when terminal_name is None");

    // Erratum 10: when ok == true even if terminal_name is None, roster hc_term MUST still update to final_term (new_name).
    let (out3, dev3, _, notifies3) = run_new_term_case(None, false);
    assert!(out3.ok, "expected ok heal: {out3:?}");
    assert_eq!(notifies3, 1);
    assert_eq!(dev3.hc_term.as_deref(), Some("dev"), "ok heal without terminal_name must still rewrite roster to final_term");
}



fn handoff_bytes(handoff_dir: &Path) -> (Option<Vec<u8>>, Option<Vec<u8>>, BTreeMap<String, Vec<u8>>) {
    let arch = handoff_dir.join("archive");
    let mut files = BTreeMap::new();
    for e in fs::read_dir(&arch).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_file() {
            files.insert(e.file_name().to_string_lossy().into(), fs::read(&p).unwrap());
        }
    }
    (fs::read(handoff_dir.join("LATEST.md")).ok(), fs::read(arch.join("INDEX.md")).ok(), files)
}

#[test]
fn s210_s2_pre_stop_signal_abort_restores_handoff_snapshot_byte_for_byte() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let ledger = root.join("ledger");
    let handoff_dir = root.join("work/handoffs/leader");
    let arch = handoff_dir.join("archive");
    fs::create_dir_all(&ledger).unwrap();
    fs::create_dir_all(&arch).unwrap();
    fs::write(ledger.join("roster.md"), "mode: M\n# r\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n").unwrap();
    fs::write(handoff_dir.join("LATEST.md"), "PREV_LATEST_BYTES\n").unwrap();
    fs::write(arch.join("INDEX.md"), "PREV_INDEX_BYTES\n").unwrap();
    fs::write(arch.join("prev.md"), "PREV_ARCHIVE_BYTES\n").unwrap();
    let before = handoff_bytes(&handoff_dir);

    fs::write(
        handoff_dir.join(".pending-handoff.md"),
        "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n",
    ).unwrap();
    let sig = Arc::new(WorkerSignalController::new());
    let sig_on_latest = Arc::clone(&sig);
    let redact_calls = Arc::new(AtomicUsize::new(0));
    let term_io = Arc::new(CreatedTermIo { name: None, starts: Arc::new(AtomicUsize::new(0)), writes: Arc::new(Mutex::new(Vec::new())) });
    let mut deps = RotateDeps::new(term_io, Arc::new(NoopMail));
    deps.redact = Some(Arc::new(move |text: &str| {
        if redact_calls.fetch_add(1, Ordering::SeqCst) >= 2 {
            sig_on_latest.request_stop();
        }
        Ok(text.to_string())
    }));
    deps.hc_get = Some(Arc::new(|_term: &str| RotateTermObs {
        state: Some("live".into()),
        pid: Some(100),
        fg_pid: Some(100),
        fg_argv: "claude".into(),
        ..Default::default()
    }));
    deps.worker_signal = Some(sig);
    deps.now_fn = Some(Arc::new(|| 1_700_000_000_000));
    let (roster, member) = resolve_rotate_context(root, "leader").expect("ctx");
    let params = ExecSurgeryParams {
        root: root.to_path_buf(),
        member,
        lock: json!({"mode":"auto","engine":"claude","startedAt":1_700_000_000_000i64,"oldNativeId":"sess-leader","hcTerm":"t-leader"}),
        hard_fallback: false,
        full_access: true,
        target: None,
        mode: Some("M".into()),
        roster: Some(roster),
        resolved_profile: None,
        detached_worker: true,
    };
    let log_fn: codinghub_lifecycle::rotate::LogFn = Arc::new(|_, _| {});
    let out = exec_surgery(&params, &deps, &log_fn);
    assert!(!out.ok, "{out:?}");
    let after = handoff_bytes(&handoff_dir);
    assert_eq!(before, after, "handoff snapshot must match byte-for-byte after pre-stop abort");
    assert!(handoff_dir.join(".pending-handoff.md").exists(), ".pending-handoff.md must be restored after pre-stop abort");
}

#[test]
fn s210_s2_roster_allows_single_question_mark_and_rejects_r5_native_ids() {
    use codinghub_project::roster::{
        parse_roster_content_with_env, update_roster_member_with_env,
        ParseRosterOptions, RosterMemberPatch,
    };
    let root = tempfile::tempdir().expect("tempdir");
    let ledger = root.path().join("ledger");
    std::fs::create_dir_all(&ledger).expect("mkdir ledger");
    let roster_md = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | claude | t-1 | sid-old | — | — | local | 在岗 | |\n";
    std::fs::write(ledger.join("roster.md"), roster_md).expect("write roster");
    let env = HashMap::from([
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("HOME".to_string(), root.path().to_string_lossy().to_string()),
    ]);
    for bad in ["—", "", "??", "id|inject", "a\nb"] {
        let patch = RosterMemberPatch { native_id: Some(bad.to_string()), ..Default::default() };
        let res = update_roster_member_with_env(root.path(), "dev", &patch, |_, _| {}, &env).expect("call");
        assert!(!res.ok, "expected rejection for nativeId={bad:?}, got {res:?}");
    }
    let ok_patch = RosterMemberPatch { native_id: Some("?".to_string()), ..Default::default() };
    let res = update_roster_member_with_env(root.path(), "dev", &ok_patch, |_, _| {}, &env).expect("call");
    assert!(res.ok, "expected '?' to be accepted, got {res:?}");
    let after = std::fs::read_to_string(ledger.join("roster.md")).expect("read roster");
    let parsed = parse_roster_content_with_env(&after, &ParseRosterOptions::default(), &env);
    let dev = parsed.members.iter().find(|m| m.role == "dev").expect("dev");
    assert_eq!(dev.native_id.as_deref(), Some("?"));
}

struct NoopMail;
impl codinghub_lifecycle::MailSender for NoopMail {
    fn send_mail(&self, _req: &codinghub_lifecycle::traits::OutboundMailRequest) -> Result<codinghub_lifecycle::traits::OutboundMailResult, codinghub_lifecycle::traits::MailSendError> {
        Ok(codinghub_lifecycle::traits::OutboundMailResult { mail_id: "m".into() })
    }
    fn read_mail(&self, _req: &codinghub_lifecycle::traits::ReadMailRequest) -> Result<codinghub_lifecycle::traits::ReadMailResult, codinghub_lifecycle::traits::MailSendError> {
        Ok(codinghub_lifecycle::traits::ReadMailResult::default())
    }
    fn kick_mail(&self, _root: &Path, _to: &str) -> Result<(), codinghub_lifecycle::traits::MailSendError> { Ok(()) }
}

struct RecordingStartIo {
    seen_hc_terms: Arc<Mutex<Vec<Option<String>>>>,
    fail_first_name_taken: bool,
}

impl TerminalIo for RecordingStartIo {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(Vec::new()) }
    fn get_terminal(&self, _hc_term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(None) }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut seen = self.seen_hc_terms.lock().unwrap();
        seen.push(req.hc_term.clone());
        if self.fail_first_name_taken && seen.len() == 1 {
            return Ok(TerminalStartOutcome {
                terminal: None,
                stdout: String::new(),
                stderr: "name_taken".into(),
                exit_code: 1,
            });
        }
        let chosen = req.hc_term.clone().unwrap_or_else(|| req.role.clone());
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name: Some(chosen.clone()),
                hc_term: chosen,
                address: Some("t-new".into()),
                engine: req.engine.clone().unwrap_or_default(),
                live: true,
                ..Default::default()
            }),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, _hc_term: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn write_terminal(&self, _hc_term: &str, _text: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn read_terminal(&self, _hc_term: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
}

#[test]
fn c2025_start_once_uses_computed_seat_name_and_name_taken_fallback() {
    let run = |roster_term: &str, fail_first: bool| -> Vec<Option<String>> {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("myproj");
        fs::create_dir_all(proj.join("ledger")).unwrap();
        fs::write(proj.join("ledger/roster.md"), claude_roster(roster_term, "sid-keep", None)).unwrap();
        let env = reuse_env(&proj);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let io = Arc::new(RecordingStartIo { seen_hc_terms: seen.clone(), fail_first_name_taken: fail_first });
        let mut ctx = HealContext::new(io, false);
        ctx.root = proj.clone();
        ctx.env = Some(env);
        ctx.proc_root = proj.join("proc");
        ctx.sleep_ms = Some(Arc::new(|_| {}));
        ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
        ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
        ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
        ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
        ctx.on_respawn_notify = Some(Arc::new(|_, _, _| {}));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = calls.clone();
        ctx.get_terminal = Some(Arc::new(move |_| {
            if calls_cb.fetch_add(1, Ordering::SeqCst) == 0 { Some(idle_shell_obs()) } else { Some(live_obs(true, Some("idle"), "", "claude")) }
        }));
        let obs = ReviveMemberObs {
            member: RosterMember::new("dev", "dev", "claude", roster_term, "sid-keep", "—", "—", "local", "在岗", ""),
            g: TerminalObservation { error: true, ..Default::default() },
            ..Default::default()
        };
        let out = heal_member(&obs, &ctx).expect("heal_member");
        assert!(out.ok, "roster_term={roster_term:?} fail_first={fail_first} -> {out:?}");
        seen.lock().unwrap().clone()
    };

    // 1. Dead t99 address -> start_terminal receives seat name "dev", NOT "t99".
    assert_eq!(run("t99", false), vec![Some("dev".to_string())]);
    // 2. First call returns name_taken -> second call receives slugged fallback "myproj-dev".
    assert_eq!(run("t99", true), vec![Some("dev".to_string()), Some("myproj-dev".to_string())]);
    // 3. Question mark, empty, or ordinary old name -> all request seat name "dev".
    for term in ["?", "", "old-term"] {
        assert_eq!(run(term, false), vec![Some("dev".to_string())], "roster_term={term:?}");
    }
}

fn run_zero_turn_shim_pointer_case(engine: &str, env_key: &str, sid: &str) -> HealOutcome {
    let tmp = TempDir::new().unwrap();
    let ledger = tmp.path().join("ledger");
    fs::create_dir_all(&ledger).unwrap();
    let acc_dir = tmp.path().join(format!("{engine}-acc"));
    fs::create_dir_all(&acc_dir).unwrap();
    let roster = format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | {engine} | t-old | {sid} | — | — | local | 在岗 | |\n"
    );
    fs::write(ledger.join("roster.md"), roster).unwrap();

    let proc_root = tmp.path().join("proc");
    let proc_env = if env_key == "HOME" {
        format!("HOME={}\0", acc_dir.to_string_lossy())
    } else {
        format!("HOME={}\0{}={}\0", tmp.path().to_string_lossy(), env_key, acc_dir.to_string_lossy())
    };
    write_proc_environ(&proc_root, 88, proc_env.as_bytes());

    let env = reuse_env(tmp.path());
    let online_obs = ReviveMemberObs {
        member: RosterMember::new("dev", "dev", engine, "t-old", sid, "—", "—", "local", "在岗", ""),
        g: TerminalObservation {
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            pid: Some(88),
            fg_pid: Some(88),
            ..Default::default()
        },
        ..Default::default()
    };
    let opts = NeedsHealOptions { now_ms: Some(1000), env: Some(env.clone()), proc_root: Some(proc_root.clone()), ..Default::default() };
    assert!(!needs_heal(&online_obs, Some(tmp.path()), &opts));

    // Process dies -> /proc/88 disappears; no ## 席位环境 and no terminal account/agy label.
    let _ = fs::remove_dir_all(proc_root.join("88"));

    let writes = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(FakeTerminalIo::new(writes, Vec::new()));
    let mut ctx = HealContext::new(io, false);
    ctx.root = tmp.path().to_path_buf();
    ctx.env = Some(env.clone());
    ctx.proc_root = proc_root;
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.get_terminal = Some(Arc::new(|_| Some(idle_shell_obs())));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| false));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
    ctx.on_respawn_notify = Some(Arc::new(|_, _, _| {}));

    let dead_obs = reuse_obs(engine, sid);
    let out = heal_member(&dead_obs, &ctx).expect("heal_member");
    if out.ok {
        assert_eq!(read_dev_member(tmp.path(), &env).native_id.as_deref(), Some("?"));
    }
    out
}

#[test]
fn s210_r2_zero_turn_shim_pointer_claude_revives_after_kill() {
    let out = run_zero_turn_shim_pointer_case("claude", "CLAUDE_CONFIG_DIR", "sid-claude-shim-0t");
    assert!(out.ok, "shim-pointer claude 0-turn revive must succeed: {out:?}");
}

#[test]
fn s210_r2_zero_turn_shim_pointer_codex_revives_after_kill() {
    let out = run_zero_turn_shim_pointer_case("codex", "CODEX_HOME", "sid-codex-shim-0t");
    assert!(out.ok, "shim-pointer codex 0-turn revive must succeed: {out:?}");
}

#[test]
fn s210_r2_zero_turn_isolated_home_agy_revives_after_kill() {
    let out = run_zero_turn_shim_pointer_case("agy", "HOME", "sid-agy-home-0t");
    assert!(out.ok, "isolated-HOME agy 0-turn revive must succeed: {out:?}");
}

#[test]
fn s210_r2_kimi_account_home_real_history_never_cold_starts() {
    let tmp = TempDir::new().unwrap();
    let ledger = tmp.path().join("ledger");
    fs::create_dir_all(&ledger).unwrap();
    let kimi_acc = tmp.path().join("kimi-acc");
    let sid = "sid-kimi-real-multi";
    let wire = kimi_acc.join(".kimi-code").join("sessions").join("wd_hash").join(sid).join("agents").join("main").join("wire.jsonl");
    fs::create_dir_all(wire.parent().unwrap()).unwrap();
    fs::write(&wire, "{\"role\":\"user\",\"content\":\"hi\"}\n").unwrap();
    let roster = format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | kimi | t-old | {sid} | — | — | local | 在岗 | |\n"
    );
    fs::write(ledger.join("roster.md"), roster).unwrap();

    let env = reuse_env(tmp.path());
    let proc_root = tmp.path().join("proc");
    let probe = build_native_probe(
        Some("kimi"),
        &env,
        None,
        Some(&kimi_acc.to_string_lossy()),
        None,
        None,
        None,
        tmp.path(),
        &proc_root,
    );
    assert!(
        codinghub_lifecycle::revive::native_file_exists(Some("kimi"), Some(sid), &probe),
        "native_file_exists must find real kimi wire.jsonl under probe.kimi_home"
    );

    // Online sampling must record transcript_seen=true (never 0-turn absent) so post-kill never cold-starts to "?".
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.account_home".to_string(), kimi_acc.to_string_lossy().to_string());
    let online_obs = ReviveMemberObs {
        member: RosterMember::new("dev", "dev", "kimi", "t-old", sid, "—", "—", "local", "在岗", ""),
        g: TerminalObservation {
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            labels: labels.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    let opts = NeedsHealOptions { now_ms: Some(1000), env: Some(env.clone()), proc_root: Some(proc_root.clone()), ..Default::default() };
    assert!(!needs_heal(&online_obs, Some(tmp.path()), &opts));
    let rec = read_presence_map(tmp.path()).remove("dev").expect("kimi presence recorded");
    assert!(rec.transcript_seen, "kimi real history must set transcript_seen=true, got {rec:?}");
    assert_eq!(read_dev_member(tmp.path(), &env).native_id.as_deref(), Some(sid));
}

fn s214_write_roster(root: &Path, engine: &str, term: &str, sid: &str) {
    fs::create_dir_all(root.join("ledger")).unwrap(); fs::write(root.join("ledger/roster.md"), format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | {engine} | {term} | {sid} | — | — | local | 在岗 | |\n"
    )).unwrap();
}

#[test]
fn s214_i664_seat_env_empty_shell_preserves_and_normal_switch_updates() {
    use codinghub_lifecycle::seat_env::{ProbeOptions, SyncOptions, probe_live_seat_env, sync_project_seat_env};
    use codinghub_project::roster::{parse_roster, update_roster_member_with_env, RosterMemberPatch};
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let (home, acc_old, acc_new) = (root.join("host-home"), root.join("acc-old"), root.join("acc-new"));
    for d in [&home, &acc_old, &acc_new] { fs::create_dir_all(d).unwrap(); }
    s214_write_roster(&root, "agy", "t-dev", "sess-dev");
    let env = HashMap::from([("HOME".to_string(), home.to_string_lossy().to_string())]);
    let m = RosterMember::new("dev", "dev", "agy", "t-dev", "sess-dev", "—", "—", "local", "在岗", "");
    let mk_obs = |argv: &[&str], pid: i64| {
        let mut o = TerminalObservation { state: Some("live".into()), fg_pid: Some(pid), fg_argv: argv.iter().map(|s| s.to_string()).collect(), ..Default::default() };
        o.labels.insert("codinghub.agy_home".into(), acc_old.to_string_lossy().to_string());
        o
    };
    for argv in [&["bash"][..], &["-bash"][..], &["zsh"][..], &["cargo", "test"][..]] {
        let info = mk_obs(argv, 901);
        let reader: codinghub_lifecycle::seat_env::ProcEnvReaderFn = Arc::new({ let h = home.to_string_lossy().to_string(); move |_pid, k, _| (k == "HOME").then_some(h.clone()) });
        let probed = probe_live_seat_env(&m, &info, &ProbeOptions { home_dir: Some(home.clone()), proc_root: Some(root.join("proc")), read_proc_env_var: Some(reader.clone()) }, &env).unwrap();
        assert_eq!(probed.account_home.as_deref(), Some(acc_old.to_str().unwrap()), "argv={argv:?}");
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let w = writes.clone();
        let info_c = info.clone();
        let res = sync_project_seat_env(&root, &SyncOptions {
            env: Some(env.clone()), home_dir: Some(home.clone()), proc_root: Some(root.join("proc")),
            read_proc_env_var: Some(reader), get_terminal: Some(Arc::new(move |_| Some(info_c.clone()))),
            set_label: Some(Arc::new(move |_t, k, v| { w.lock().unwrap().push(format!("{k}={v}")); codinghub_lifecycle::LabelSetResult::success() })),
            ..Default::default()
        });
        assert!(res.labels_updated.is_empty() && writes.lock().unwrap().is_empty(), "must not rewrite agy_home for argv={argv:?}");
        assert_eq!(parse_roster(&root).unwrap().seat_envs[0].account_home.as_deref(), Some(acc_old.to_str().unwrap()));
    }
    for argv in [&["agy", "--conversation", "c1"][..], &["node", "/usr/local/bin/agy"][..]] {
        let _ = update_roster_member_with_env(&root, "dev", &RosterMemberPatch { engine: Some("agy".into()), ..Default::default() }, |_, _| {}, &env);
        let info = mk_obs(argv, 902);
        let reader: codinghub_lifecycle::seat_env::ProcEnvReaderFn = Arc::new({ let a = acc_new.to_string_lossy().to_string(); move |_pid, k, _| (k == "HOME").then_some(a.clone()) });
        let probed = probe_live_seat_env(&m, &info, &ProbeOptions { home_dir: Some(home.clone()), proc_root: Some(root.join("proc")), read_proc_env_var: Some(reader.clone()) }, &env).unwrap();
        assert_eq!(probed.account_home.as_deref(), Some(acc_new.to_str().unwrap()), "argv={argv:?}");
        let info_c = info.clone();
        let res = sync_project_seat_env(&root, &SyncOptions {
            env: Some(env.clone()), home_dir: Some(home.clone()), proc_root: Some(root.join("proc")),
            read_proc_env_var: Some(reader), get_terminal: Some(Arc::new(move |_| Some(info_c.clone()))),
            set_label: Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success())),
            ..Default::default()
        });
        assert_eq!(res.labels_updated.len(), 1, "normal agy switch must update label for argv={argv:?}");
        assert_eq!(parse_roster(&root).unwrap().seat_envs[0].account_home.as_deref(), Some(acc_new.to_str().unwrap()));
    }
}

#[test]
fn s214_i663_cas_hc_term_orphan_stop_and_dash_native_id() {
    use codinghub_project::roster::{RosterMemberPatch, parse_roster, update_roster_member_with_env};
    struct CasStopIo { created: String, stopped: Arc<Mutex<Vec<String>>> }
    impl TerminalIo for CasStopIo {
        fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(Vec::new()) }
        fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(None) }
        fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
            Ok(TerminalStartOutcome { terminal: Some(TerminalSnapshot { role: req.role.clone(), name: Some(self.created.clone()), hc_term: self.created.clone(), address: Some(self.created.clone()), engine: req.engine.clone().unwrap_or_default(), live: true, ..Default::default() }), stdout: String::new(), stderr: String::new(), exit_code: 0 })
        }
        fn stop_terminal(&self, t: &str) -> Result<(), CoreRpcError> { self.stopped.lock().unwrap().push(t.to_string()); Ok(()) }
        fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
    }
    let dir = TempDir::new().unwrap();
    let (root, home) = (dir.path().to_path_buf(), dir.path().join("home"));
    fs::create_dir_all(home.join(".claude/projects/p")).unwrap();
    fs::write(home.join(".claude/projects/p/sess-dev.jsonl"), "{}\n").unwrap();
    s214_write_roster(&root, "claude", "t-dev", "sess-dev");
    let env = HashMap::from([("HOME".to_string(), home.to_string_lossy().to_string())]);
    for bad in ["-abc", "--dangerously-skip-permissions"] {
        let r = update_roster_member_with_env(&root, "dev", &RosterMemberPatch { native_id: Some(bad.into()), ..Default::default() }, |_, _| {}, &env).unwrap();
        assert!(!r.ok && r.error.as_deref().unwrap_or("").contains("非法会话"), "bad={bad} got {r:?}");
    }
    assert_eq!(parse_roster(&root).unwrap().members.iter().find(|m| m.name == "dev").unwrap().native_id.as_deref(), Some("sess-dev"));
    assert!(update_roster_member_with_env(&root, "dev", &RosterMemberPatch { native_id: Some("?".into()), ..Default::default() }, |_, _| {}, &env).unwrap().ok);
    assert!(update_roster_member_with_env(&root, "dev", &RosterMemberPatch { native_id: Some("abc-123".into()), ..Default::default() }, |_, _| {}, &env).unwrap().ok);

    let mk_ctx = |io: Arc<CasStopIo>, inject_rebind: bool| {
        let (r_mut, e_mut, calls) = (root.clone(), env.clone(), Arc::new(Mutex::new(0usize)));
        let mut ctx = HealContext::new(io, false); ctx.root = root.clone();
        ctx.env = Some(env.clone()); ctx.home_dir = Some(home.clone());
        ctx.sleep_ms = Some(Arc::new(|_| {}));
        ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
        ctx.resolve_runtime = Some(Arc::new(|_, _, _| RuntimeOverride::default()));
        ctx.get_terminal = Some(Arc::new(move |_| {
            let mut n = calls.lock().unwrap(); *n += 1;
            if *n == 1 {
                if inject_rebind { let _ = update_roster_member_with_env(&r_mut, "dev", &RosterMemberPatch { hc_term: Some("t-manual".into()), ..Default::default() }, |_, _| {}, &e_mut); }
                Some(TerminalObservation { state: Some("live".into()), fg_pid: Some(555), fg_argv: vec!["bash".into()], ..Default::default() })
            } else {
                Some(TerminalObservation { state: Some("live".into()), fg_pid: Some(556), fg_argv: vec!["claude".into()], status_present: true, status_state: Some("working".into()), ..Default::default() })
            }
        }));
        ctx
    };
    let obs = ReviveMemberObs { member: RosterMember::new("dev", "dev", "claude", "t-dev", "sess-dev", "—", "—", "local", "在岗", ""), g: TerminalObservation { state: Some("exited".into()), ..Default::default() }, ..Default::default() };
    s214_write_roster(&root, "claude", "t-dev", "sess-dev");
    let io_cas = Arc::new(CasStopIo { created: "t-new-orphan".into(), stopped: Arc::new(Mutex::new(Vec::new())) });
    let out_cas = heal_member(&obs, &mk_ctx(io_cas.clone(), true)).unwrap();
    assert!(!out_cas.ok && out_cas.reason == "roster_cas_conflict", "{out_cas:?}");
    assert_eq!(parse_roster(&root).unwrap().members.iter().find(|m| m.name == "dev").unwrap().hc_term.as_deref(), Some("t-manual"));
    assert!(io_cas.stopped.lock().unwrap().iter().any(|t| t == "t-new-orphan") && !io_cas.stopped.lock().unwrap().iter().any(|t| t == "t-manual"));

    s214_write_roster(&root, "claude", "t-dev", "sess-dev");
    let obs_miss = ReviveMemberObs { member: RosterMember::new("ghost", "ghost", "claude", "t-dev", "sess-dev", "—", "—", "local", "在岗", ""), g: TerminalObservation { state: Some("exited".into()), ..Default::default() }, ..Default::default() };
    let io_miss = Arc::new(CasStopIo { created: "t-new-miss".into(), stopped: Arc::new(Mutex::new(Vec::new())) });
    let out_miss = heal_member(&obs_miss, &mk_ctx(io_miss.clone(), false)).unwrap();
    assert!(!out_miss.ok && out_miss.reason == "roster_rewrite_failed", "{out_miss:?}");

    s214_write_roster(&root, "claude", "t-dev", "sess-dev");
    let io_ok = Arc::new(CasStopIo { created: "t-new-ok".into(), stopped: Arc::new(Mutex::new(Vec::new())) });
    let out_ok = heal_member(&obs, &mk_ctx(io_ok.clone(), false)).unwrap();
    assert!(out_ok.ok && out_ok.reason == "healed_new", "{out_ok:?}");
    assert_eq!(parse_roster(&root).unwrap().members.iter().find(|m| m.name == "dev").unwrap().hc_term.as_deref(), Some("t-new-ok"));
}
