//! Stage 206-S1 Round 2 final2 verification tests (Items 1, 2, 3).

use codinghub_lifecycle::rotate::blue_green::{
    BlueGreenCtx, finish_committed_cutover_if_needed, recover_stale_rotate_lock,
    restore_stashed_draft_after_complete, run_same_engine_blue_green,
    stash_old_draft_with_transport,
};
use codinghub_lifecycle::rotate::{
    RotateCaller, RotateDeps, RotateTermObs, lock as rotate_lock, noop_log,
    prepare::{CmdOpts, CmdParams, cmd_complete, resolve_rotate_context},
};
use codinghub_lifecycle::traits::{
    MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest,
    ReadMailResult, TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_mail::hc::HcResult as MailHcResult;
use codinghub_mail::pty_lock::PasteOutcome as MailPasteOutcome;
use codinghub_mail::steps::screen::ScreenTransport;
use codinghub_mail::steps::stash::list_stashes;
use codinghub_rpc_types::CoreRpcError;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

const ROSTER_TMPL: &str = "\
mode: M

## 成员

| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|---|---|
| human | human | — | — | — | — | — | local | — | |
| leader | leader | claude | t-leader | sess-leader-1 | — | sp-1 | local | 在岗 | |
| coder | coder | claude | t-coder-0 | sess-g0 | — | sp-1 | local | 在岗 | |

## subcli

| 名字 | 父级名字 | 父级终端 | 引擎 | hc终端 | 状态 |
|---|---|---|---|---|---|
| sub-a | leader | t-leader | codex | t-sub-a | 在岗 |
| sub-b | coder | t-coder-0 | codex | t-sub-b | 在岗 |

## 席位环境

| 名字 | 引擎 | 原生会话id | 账号主目录 | 实例目录 |
|---|---|---|---|---|
| leader | claude | sess-leader-1 | ~/.claude-leader | — |
| coder | claude | sess-g0 | ~/.claude-coder | — |
";

struct MockScreenState {
    screens: HashMap<String, String>,
    fail_read: bool,
    fail_paste: bool,
    sleeps: Vec<u64>,
    pastes: Vec<(String, String)>,
    keys: Vec<(String, Vec<String>)>,
}

impl Default for MockScreenState {
    fn default() -> Self {
        Self {
            screens: HashMap::new(),
            fail_read: false,
            fail_paste: false,
            sleeps: Vec::new(),
            pastes: Vec::new(),
            keys: Vec::new(),
        }
    }
}

struct MockTransport(Arc<Mutex<MockScreenState>>);

impl ScreenTransport for MockTransport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> MailHcResult {
        let cmd = args.first().map(String::as_str).unwrap_or("");
        let term = args.get(1).map(String::as_str).unwrap_or("");
        let mut st = self.0.lock().unwrap();
        match cmd {
            "get" => MailHcResult {
                status: 0,
                out: json!({ "state": "live", "address": term, "name": term, "status": { "state": "idle" } }).to_string(),
                err: String::new(),
                error: None,
            },
            "read" => {
                if st.fail_read {
                    return MailHcResult { status: 1, out: String::new(), err: "read_err".into(), error: Some("read_err".into()) };
                }
                let text = st.screens.get(term).cloned().unwrap_or_default();
                MailHcResult { status: 0, out: json!({ "text": text, "complete": true }).to_string(), err: String::new(), error: None }
            }
            "keys" => {
                st.keys.push((term.into(), args[2..].to_vec()));
                MailHcResult { status: 0, out: String::new(), err: String::new(), error: None }
            }
            _ => MailHcResult { status: 1, out: String::new(), err: "unsupported".into(), error: None },
        }
    }
    fn is_circuit_open(&self, _term: &str) -> bool { false }
    fn sleep_ms(&self, ms: u64) { self.0.lock().unwrap().sleeps.push(ms); }
    fn now_ms(&self) -> i64 { 1_770_000_000_000 }
    fn paste_no_enter(&self, term: &str, text: &str) -> MailPasteOutcome {
        let mut st = self.0.lock().unwrap();
        st.pastes.push((term.into(), text.into()));
        if st.fail_paste {
            return MailPasteOutcome { ok: false, skipped: false, reason: Some("paste_err".into()), error: Some("paste_err".into()), bytes: 0, cols: 0, rows: 0 };
        }
        // Reflect pasted draft inside input box so paste_draft_verified verifies `exact`
        let cur = st.screens.get(term).cloned().unwrap_or_default();
        let updated = if cur.contains("❯ ") {
            cur.replacen("❯ ", &format!("❯ {text}"), 1)
        } else if cur.contains("> ") {
            cur.replacen("> ", &format!("> {text}"), 1)
        } else {
            cur.replacen("› ", &format!("› {text}"), 1)
        };
        st.screens.insert(term.into(), updated);
        MailPasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 80, rows: 24 }
    }
}

fn empty_screen(engine: &str) -> String {
    match engine {
        "codex" => "› \n\n? for shortcuts\n".into(),
        "agy" => "────────────\n> \n────────────\n".into(),
        _ => "────────────\n❯ \n────────────\n".into(),
    }
}

fn draft_screen_30_lines(engine: &str) -> (String, String) {
    let lines: Vec<String> = (1..=30).map(|i| format!("draft-line-{i:02}-{engine}")).collect();
    let expected = lines.join("\n");
    let mut body = String::new();
    let glyph = match engine { "codex" => "›", "agy" => ">", _ => "❯" };
    body.push_str(&format!("{glyph} {}\n", lines[0]));
    for l in &lines[1..] {
        body.push_str(&format!("  {l}\n"));
    }
    let screen = match engine {
        "codex" => format!("{body}\n? for shortcuts\n"),
        _ => format!("────────────\n{body}────────────\n"),
    };
    (screen, expected)
}

#[test]
fn final2_item1_stash_all_three_engines_and_paste_restore() {
    for engine in ["claude", "codex", "agy"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // 1a. 30-line draft -> stashed to work/mail/coder/.stash/*.md + .json (state=pending_restore)
        let (scr30, expected30) = draft_screen_30_lines(engine);
        let st = Arc::new(Mutex::new(MockScreenState::default()));
        st.lock().unwrap().screens.insert("t-old".into(), scr30);
        let tr = Arc::new(MockTransport(Arc::clone(&st)));
        let got = stash_old_draft_with_transport(tr.as_ref(), root, "coder", "t-old", engine)
            .unwrap_or_else(|e| panic!("{engine} 30-line stash failed: {e}"));
        let got_text = got.expect("30-line draft must be returned");
        assert!(got_text.contains("draft-line-01") && got_text.contains("draft-line-30"), "{engine}: {got_text}");
        let stashes = list_stashes(root, "coder");
        assert_eq!(stashes.len(), 1, "{engine}: must create 1 .stash record");
        assert_eq!(stashes[0].meta.state, "pending_restore");
        assert_eq!(stashes[0].text.trim(), expected30.trim(), "{engine}: 30-line draft preserved verbatim");

        // 1b. Modal covering input box -> retries 3x with 1000ms sleep -> Err (abort pre-cutover)
        let st_m = Arc::new(Mutex::new(MockScreenState::default()));
        st_m.lock().unwrap().screens.insert("t-old".into(), "Try new model\n1. Switch\n2. Keep\nPress Enter to confirm\n".into());
        let tr_m = Arc::new(MockTransport(Arc::clone(&st_m)));
        let err_m = stash_old_draft_with_transport(tr_m.as_ref(), root, "coder", "t-old", engine).unwrap_err();
        assert!(err_m.contains("old_input_unrecognized_after_3_retries"), "{engine}: {err_m}");
        assert_eq!(st_m.lock().unwrap().sleeps, vec![1_000, 1_000], "{engine}: must retry 3x with 1s sleeps");

        // 1c. Screen-read failure -> retries 3x with 1000ms sleep -> Err
        let st_f = Arc::new(Mutex::new(MockScreenState { fail_read: true, ..Default::default() }));
        let tr_f = Arc::new(MockTransport(Arc::clone(&st_f)));
        let err_f = stash_old_draft_with_transport(tr_f.as_ref(), root, "coder", "t-old", engine).unwrap_err();
        assert!(err_f.contains("old_input_unrecognized_after_3_retries"), "{engine}: {err_f}");
        assert_eq!(st_f.lock().unwrap().sleeps, vec![1_000, 1_000], "{engine}: read fail must retry 3x");

        // 1d. Genuinely empty input box -> Ok(None) with 0 retries
        let st_e = Arc::new(Mutex::new(MockScreenState::default()));
        st_e.lock().unwrap().screens.insert("t-old".into(), empty_screen(engine));
        let tr_e = Arc::new(MockTransport(Arc::clone(&st_e)));
        let res_e = stash_old_draft_with_transport(tr_e.as_ref(), root, "coder", "t-old", engine).unwrap();
        assert!(res_e.is_none(), "{engine}: empty box must return Ok(None)");
        assert!(st_e.lock().unwrap().sleeps.is_empty(), "{engine}: empty box needs 0 retries");

        // 1e. Verified paste-back to t_new WITHOUT Enter; failure keeps stash + logs rotate.log
        let noop_io = Arc::new(SimpleIo::default());
        let mut deps = RotateDeps::new(noop_io, Arc::new(NoopMail));
        deps.env.insert("HOME".into(), root.join("home").to_string_lossy().to_string());
        let st_p_fail = Arc::new(Mutex::new(MockScreenState { fail_paste: true, ..Default::default() }));
        st_p_fail.lock().unwrap().screens.insert("t-new".into(), empty_screen(engine));
        deps.screen_transport = Some(Arc::new(MockTransport(Arc::clone(&st_p_fail))));
        let out_fail = restore_stashed_draft_after_complete(root, "coder", "t-new", engine, false, &deps, &noop_log());
        assert!(!out_fail.restored, "{engine}: failed paste must return restored=false");
        assert_eq!(list_stashes(root, "coder").len(), 1, "{engine}: failed paste MUST preserve stash file");
        let log_txt = std::fs::read_to_string(rotate_lock::mail_dir(root, "coder").parent().unwrap().parent().unwrap().join("handoffs/coder/rotate.log")).unwrap_or_default();
        assert!(log_txt.contains("draft_restore_failed"), "{engine}: must log draft_restore_failed, got {log_txt}");

        // Now paste succeeds cleanly (NO Enter key!)
        let st_p_ok = Arc::new(Mutex::new(MockScreenState::default()));
        st_p_ok.lock().unwrap().screens.insert("t-new".into(), empty_screen(engine));
        deps.screen_transport = Some(Arc::new(MockTransport(Arc::clone(&st_p_ok))));
        // Replace stash text with single-line so MockTransport exact match verifies cleanly
        let stashes_now = list_stashes(root, "coder");
        std::fs::write(&stashes_now[0].md_path, "restore-me-no-enter").unwrap();
        let out_ok = restore_stashed_draft_after_complete(root, "coder", "t-new", engine, false, &deps, &noop_log());
        assert!(out_ok.restored, "{engine}: verified paste must succeed");
        assert!(st_p_ok.lock().unwrap().keys.is_empty(), "{engine}: paste MUST NOT send Enter");
        assert!(list_stashes(root, "coder").is_empty(), "{engine}: exact paste cleans stash");
    }
}

#[derive(Default)]
struct SimpleIoState {
    terms: HashMap<String, TerminalSnapshot>,
    screens: HashMap<String, String>,
    stopped: Vec<String>,
    writes: Vec<(String, String)>,
    keys: Vec<(String, String)>,
    labels: Vec<(String, String, String)>,
    started: Vec<TerminalStartRequest>,
}

#[derive(Default)]
struct SimpleIo(Arc<Mutex<SimpleIoState>>);

impl TerminalIo for SimpleIo {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().terms.values().cloned().collect()) }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().terms.get(term).cloned()) }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> { Ok(self.0.lock().unwrap().screens.get(term).cloned().unwrap_or_else(|| "────────────\n❯ \n────────────\n".into())) }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        let mut st = self.0.lock().unwrap();
        st.writes.push((term.into(), text.into()));
        let effective = if let Some(rest) = text.strip_prefix("bash '").and_then(|s| s.strip_suffix('\'')) {
            let body = std::fs::read_to_string(rest).unwrap_or_default();
            if !body.is_empty() { st.writes.push((term.into(), body.clone())); }
            body
        } else { text.to_string() };
        if effective.contains("LATEST.md") {
            let cur = st.screens.get(term).cloned().unwrap_or_else(|| "────────────\n❯ \n────────────\n".into());
            st.screens.insert(term.into(), format!("{effective}\nThinking...\n{cur}"));
        }
        Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> { self.0.lock().unwrap().keys.push((term.into(), key.into())); Ok(()) }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
        let mut st = self.0.lock().unwrap();
        st.labels.push((term.into(), key.into(), value.into()));
        if let Some(t) = st.terms.get_mut(term) { t.labels.insert(key.into(), value.into()); }
        Ok(())
    }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut st = self.0.lock().unwrap();
        st.started.push(req.clone());
        let name = req.hc_term.clone().unwrap_or_else(|| "green-term".into());
        let eng = req.labels.get("codinghub.engine").cloned().unwrap_or_else(|| "claude".into()); let snap = TerminalSnapshot { name: Some(name.clone()), role: req.role.clone(), live: true, pid: Some(3000), fg_pid: Some(3001), fg_argv: vec![eng], labels: req.labels.clone(), ..Default::default() };
        st.terms.insert(name.clone(), snap.clone());
        st.screens.insert(name, "────────────\n❯ \n────────────\n".into());
        Ok(TerminalStartOutcome { exit_code: 0, stdout: String::new(), stderr: String::new(), terminal: Some(snap) })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        let mut st = self.0.lock().unwrap();
        st.stopped.push(term.into());
        st.terms.remove(term);
        Ok(())
    }
}

struct NoopMail;
impl MailSender for NoopMail {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> { Ok(OutboundMailResult { mail_id: "m1".into() }) }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(ReadMailResult::default()) }
    fn kick_mail(&self, _root: &Path, _to: &str) -> Result<(), MailSendError> { Ok(()) }
}

#[test]
fn final2_item2_grid_f_stale_lock_recovery_post_and_pre_cutover() {
    // Case A: Post-roster kill -9 + core restart -> stops oldTerm, promotes labels, rebinds mail,
    // keeps lock in awaiting_new so subsequent --complete succeeds cleanly!
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::write(root.join("ledger/roster.md"), ROSTER_TMPL.replace("t-coder-0", "coder-r111111").replace("sess-g0", "sess-new-f")).unwrap();
    std::fs::create_dir_all(root.join("work/handoffs/coder")).unwrap();
    std::fs::write(root.join("work/handoffs/coder/LATEST.md"), "---\nnew_session_id: sess-new-f\nengine: claude\n---\n# Handoff\n").unwrap();
    let qdir = rotate_lock::mail_dir(root, "coder").join("queue");
    std::fs::create_dir_all(&qdir).unwrap();
    std::fs::write(qdir.join("m1.json"), json!({"id": "m1", "targetTerm": "t-coder-0"}).to_string()).unwrap();

    let lock = json!({
        "pid": 999999, "phase": "cutover_roster", "role": "coder", "engine": "claude",
        "oldTerm": "t-coder-0", "stagingTerm": "coder-r111111", "newNativeId": "sess-new-f"
    });
    rotate_lock::write_rotate_lock(root, "coder", &lock).unwrap();

    let io_st = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st.lock().unwrap().terms.insert("t-coder-0".into(), TerminalSnapshot { name: Some("t-coder-0".into()), role: "coder".into(), live: true, ..Default::default() });
    io_st.lock().unwrap().terms.insert("coder-r111111".into(), TerminalSnapshot { name: Some("coder-r111111".into()), role: "coder".into(), live: true, state: Some("live".into()), pid: Some(3000), fg_pid: Some(3001), fg_argv: vec!["claude".into()], labels: BTreeMap::from([("codinghub.lifecycle".into(), "rotating".into())]), ..Default::default() });
    let mut deps = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st))), Arc::new(NoopMail));
    deps.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps.env.insert("HOME".into(), root.join("home").to_string_lossy().to_string());

    let deleted = recover_stale_rotate_lock(root, "coder", &lock, &deps, &noop_log());
    assert!(!deleted, "Grid F: post-roster stale lock must NOT be deleted");
    let rlog = std::fs::read_to_string(root.join("work/handoffs/coder/rotate.log")).unwrap_or_default();
    assert!(io_st.lock().unwrap().stopped.contains(&"t-coder-0".to_string()), "Grid F: oldTerm MUST be stopped; log={rlog}");
    assert!(!io_st.lock().unwrap().stopped.contains(&"coder-r111111".to_string()), "Grid F: newTerm MUST stay alive");
    let after_lock = rotate_lock::read_rotate_lock(root, "coder").expect("lock must remain for --complete");
    assert_eq!(after_lock.get("phase").and_then(|v| v.as_str()), Some("awaiting_new"));
    assert_eq!(after_lock.get("hcTerm").and_then(|v| v.as_str()), Some("coder-r111111"));
    let rebound_q: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(qdir.join("m1.json")).unwrap()).unwrap();
    assert_eq!(rebound_q.get("targetTerm").and_then(|v| v.as_str()), Some("coder-r111111"));

    // Subsequent --complete succeeds cleanly
    let mut comp_deps = deps.clone();
    comp_deps.caller_hc_term = Some("coder-r111111".into());
    let (roster, member) = resolve_rotate_context(root, "coder").unwrap();
    let comp_out = cmd_complete(
        &CmdParams { root: root.to_path_buf(), roster, member, caller: RotateCaller { role: "coder".into(), ..RotateCaller::human() }, opts: CmdOpts::default(), worker_nonce: None },
        &comp_deps, &noop_log(),
    ).expect("subsequent --complete must succeed");
    assert_eq!(comp_out.exit_code, 0);
    assert!(rotate_lock::read_rotate_lock(root, "coder").is_none(), "--complete removes lock");

    // Case B: Pre-cutover kill (roster still points to oldTerm) -> stops stagingTerm, clears oldTerm lifecycle, deletes lock
    let dir2 = tempfile::tempdir().unwrap();
    let root2 = dir2.path();
    std::fs::create_dir_all(root2.join("ledger")).unwrap();
    std::fs::write(root2.join("ledger/roster.md"), ROSTER_TMPL).unwrap();
    let lock2 = json!({ "pid": 999999, "phase": "preparing", "role": "coder", "oldTerm": "t-coder-0", "stagingTerm": "coder-r222222" });
    rotate_lock::write_rotate_lock(root2, "coder", &lock2).unwrap();
    let io_st2 = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st2.lock().unwrap().terms.insert("t-coder-0".into(), TerminalSnapshot { name: Some("t-coder-0".into()), role: "coder".into(), live: true, ..Default::default() });
    io_st2.lock().unwrap().terms.insert("coder-r222222".into(), TerminalSnapshot { name: Some("coder-r222222".into()), role: "coder".into(), live: true, labels: BTreeMap::from([("codinghub.rotate_staging".into(), "coder".into())]), ..Default::default() });
    let mut deps2 = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st2))), Arc::new(NoopMail));
    deps2.env.insert("HOME".into(), root2.join("home").to_string_lossy().to_string());
    deps2.hc = None;
    let deleted2 = recover_stale_rotate_lock(root2, "coder", &lock2, &deps2, &noop_log());
    assert!(deleted2, "pre-cutover stale lock must be deleted");
    assert!(io_st2.lock().unwrap().stopped.contains(&"coder-r222222".to_string()), "stagingTerm stopped");
    assert!(!io_st2.lock().unwrap().stopped.contains(&"t-coder-0".to_string()), "oldTerm stays alive");
    assert!(rotate_lock::read_rotate_lock(root2, "coder").is_none());
    let _ = finish_committed_cutover_if_needed(root2, "coder", &lock2, &deps2, &noop_log());
}

#[test]
fn final2_item3_grid_g_three_consecutive_rotations_preserve_model_effort_account() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    // Simulate host ~/.claude/settings.json defaulting to "opus" (exact Grid G bug trigger!)
    std::fs::write(home.join(".claude/settings.json"), r#"{"model":"opus"}"#).unwrap();
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::write(root.join("ledger/roster.md"), ROSTER_TMPL).unwrap();
    std::fs::create_dir_all(root.join("work/runtime")).unwrap();
    std::fs::write(
        root.join("work/runtime/seat-runtime.json"),
        json!({ "updatedAt": "2026-12-27T00:00:00Z", "members": { "coder": { "model": "claude-haiku-4-5-20251001", "effort": "low", "readAt": "2026-12-27T00:00:00Z", "nativeId": "sess-g0" } } }).to_string(),
    ).unwrap();

    let io_st = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st.lock().unwrap().terms.insert("t-coder-0".into(), TerminalSnapshot { name: Some("t-coder-0".into()), role: "coder".into(), live: true, pid: Some(2000), fg_pid: Some(2001), fg_argv: vec!["claude".into()], ..Default::default() });
    io_st.lock().unwrap().screens.insert("t-coder-0".into(), "────────────\n❯ \n────────────\n".into());

    let mut cur_term = "t-coder-0".to_string();
    let mut cur_id = "sess-g0".to_string();

    for round in 1..=3 {
        let next_id = format!("sess-g{round}");
        let mut deps = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st))), Arc::new(NoopMail));
        deps.env.insert("CODINGHUB_TEST".into(), "1".into());
        deps.env.insert("HOME".into(), home.to_string_lossy().to_string());
        deps.host_home = Some(home.clone());
        deps.home_dir = Some(home.clone());
        deps.hc = None;
        deps.engine_wait_ms_fn = Some(Arc::new(|| 150));
        deps.new_id_timeout_ms_fn = Some(Arc::new(|| 150));
        deps.ready_settle_ms_fn = Some(Arc::new(|| 10));
        deps.poll_ms_fn = Some(Arc::new(|| 10));
        let cur_s = cur_id.clone();
        let nxt_s = next_id.clone();
        let call_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        deps.list_engine_session_ids = Some(Arc::new(move |_, _| {
            if call_n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { vec![cur_s.clone()] } else { vec![cur_s.clone(), nxt_s.clone()] }
        }));

        // Resolve model & effort exactly like surgery.rs does before calling blue_green
        let rt = codinghub_engines::resolve_resume_runtime_config("claude", &codinghub_engines::ResumeRuntimeProbe {
            cwd: Some(root.to_path_buf()), home: Some(home.clone()), session_id: Some(cur_id.clone()), read_settings: true, ..Default::default()
        });
        assert_eq!(rt.model.as_deref(), Some("claude-haiku-4-5-20251001"), "round {round}: model must NOT fall back to opus");
        assert_eq!(rt.effort.as_deref(), Some("low"), "round {round}: effort must stay low");

        let extra_args = rt.extra_args.clone();
        let g0 = RotateTermObs {
            state: Some("live".into()), fg_argv: "claude".into(), pid: Some(2000), fg_pid: Some(2001),
            status: Some(json!({"state": "idle"})), cwd: Some(root.to_string_lossy().to_string()), ..Default::default()
        };
        let handoff_dir = root.join("work/handoffs/coder");
        std::fs::create_dir_all(&handoff_dir).unwrap();
        rotate_lock::write_rotate_lock(root, "coder", &json!({ "pid": 12345, "phase": "preparing", "role": "coder", "engine": "claude", "oldTerm": cur_term })).unwrap();

        let writes_before = io_st.lock().unwrap().writes.len();
        let out = run_same_engine_blue_green(BlueGreenCtx {
            root, role: "coder", old_term: &cur_term, engine: "claude", launch_engine: "claude",
            explicit_agent_choice: false, old_native_id: Some(&cur_id), prior_native_id: Some(&cur_id),
            g0: &g0, extra_args: &extra_args, full_access: true, disable_native: false,
            first_sentence: "Read work/handoffs/coder/LATEST.md now.", rotate_id: &format!("r00000{round}"),
            handoff_dir: &handoff_dir, switch_start_ms: 1_770_000_000_000 + round as i64 * 1000,
            pre_existing_ids: None, target_profile_id: "", resolved_profile: None, deps: &deps, on_log: &noop_log(),
        });
        assert!(out.ok && out.exit_code == 0, "round {round} failed: {out:?}");

        let launch_cmd = io_st.lock().unwrap().writes[writes_before..].iter()
            .find(|(_, w)| w.contains("claude"))
            .map(|(t, w)| (t.clone(), w.clone()))
            .expect("launch command written");
        assert!(launch_cmd.1.contains("claude-haiku-4-5-20251001"), "round {round} launch dropped haiku: {}", launch_cmd.1);
        assert!(launch_cmd.1.contains("low"), "round {round} launch dropped low effort: {}", launch_cmd.1);
        assert!(!launch_cmd.1.contains("'opus'"), "round {round} launch fell back to opus: {}", launch_cmd.1);

        let rt_members = codinghub_lifecycle::seat_runtime::read_seat_runtime_members(root);
        let m = rt_members.get("coder").expect("seat-runtime entry present");
        assert_eq!(codinghub_lifecycle::seat_runtime::member_scalar(&m.native_id), Some(next_id.as_str()));
        assert_eq!(codinghub_lifecycle::seat_runtime::member_scalar(&m.model), Some("claude-haiku-4-5-20251001"));
        assert_eq!(codinghub_lifecycle::seat_runtime::member_scalar(&m.effort), Some("low"));

        cur_term = launch_cmd.0;
        cur_id = next_id;
    }
}

#[test]
fn final3_agy_user_input_and_unrecognized_transcript_fallback_esc_to_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::write(root.join("ledger/roster.md"), ROSTER_TMPL.replace("claude", "agy")).unwrap();
    let handoff_dir = root.join("work/handoffs/coder");
    std::fs::create_dir_all(&handoff_dir).unwrap();

    // Case 1: Real agy transcript format {"type":"USER_INPUT","source":"USER_EXPLICIT","content":"..."}
    let io_st = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st.lock().unwrap().terms.insert("t-coder-0".into(), TerminalSnapshot { name: Some("t-coder-0".into()), role: "coder".into(), live: true, pid: Some(2000), fg_pid: Some(2001), fg_argv: vec!["agy".into()], ..Default::default() });
    io_st.lock().unwrap().screens.insert("t-coder-0".into(), "────────────\n> \n────────────\n".into());
    let mut deps = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st))), Arc::new(NoopMail));
    deps.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps.env.insert("HOME".into(), root.join("home").to_string_lossy().to_string());
    deps.hc = None;
    deps.engine_wait_ms_fn = Some(Arc::new(|| 150));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 150));
    deps.ready_settle_ms_fn = Some(Arc::new(|| 10));
    deps.poll_ms_fn = Some(Arc::new(|| 10));
    deps.agy_rearm_timeout_ms = Some(10);
    let call_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    deps.list_engine_session_ids = Some(Arc::new(move |_, _| {
        if call_n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { vec!["sess-g0".into()] } else { vec!["sess-g0".into(), "sess-agy-1".into()] }
    }));
    let tf = root.join("agy-real.jsonl");
    let tf_c = tf.clone();
    let io_c = Arc::clone(&io_st);
    deps.resolve_transcript_path = Some(Arc::new(move |_, _, _| {
        let sent = io_c.lock().unwrap().writes.iter().find(|(_, w)| w.contains("LATEST.md")).map(|(_, w)| w.clone()).unwrap_or_default();
        let u = json!({"type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "Read work/handoffs/coder/LATEST.md now."});
        let a = json!({"type": "ASSISTANT_RESPONSE", "content": "收到，正在读取 LATEST.md"});
        let _ = &sent;
        std::fs::write(&tf_c, format!("{u}\n{a}\n")).unwrap();
        Some(tf_c.clone())
    }));
    deps.hc_read = Some(Arc::new(|_| "────────────\n> \n────────────\n".into()));
    rotate_lock::write_rotate_lock(root, "coder", &json!({ "pid": 12345, "phase": "preparing", "role": "coder", "engine": "agy", "oldTerm": "t-coder-0" })).unwrap();
    let g0 = RotateTermObs { state: Some("live".into()), fg_argv: "agy".into(), pid: Some(2000), fg_pid: Some(2001), status: Some(json!({"state": "idle"})), cwd: Some(root.to_string_lossy().to_string()), labels: BTreeMap::from([("codinghub.engine".into(), "agy".into())]), ..Default::default() };
    let out = run_same_engine_blue_green(BlueGreenCtx {
        root, role: "coder", old_term: "t-coder-0", engine: "agy", launch_engine: "agy",
        explicit_agent_choice: false, old_native_id: Some("sess-g0"), prior_native_id: Some("sess-g0"),
        g0: &g0, extra_args: &[], full_access: true, disable_native: false,
        first_sentence: "Read work/handoffs/coder/LATEST.md now.", rotate_id: "r333331",
        handoff_dir: &handoff_dir, switch_start_ms: 1_770_000_000_000,
        pre_existing_ids: None, target_profile_id: "", resolved_profile: None, deps: &deps, on_log: &noop_log(),
    });
    assert!(out.ok && out.exit_code == 0, "agy USER_INPUT format must pass: {out:?}");

    // Case 2: Unrecognized transcript format -> falls back to screen with `esc to cancel`
    let dir2 = tempfile::tempdir().unwrap();
    let root2 = dir2.path();
    std::fs::create_dir_all(root2.join("ledger")).unwrap();
    std::fs::write(root2.join("ledger/roster.md"), ROSTER_TMPL.replace("claude", "agy")).unwrap();
    let handoff2 = root2.join("work/handoffs/coder");
    std::fs::create_dir_all(&handoff2).unwrap();
    let io_st2 = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st2.lock().unwrap().terms.insert("t-coder-0".into(), TerminalSnapshot { name: Some("t-coder-0".into()), role: "coder".into(), live: true, pid: Some(2000), fg_pid: Some(2001), fg_argv: vec!["agy".into()], ..Default::default() });
    io_st2.lock().unwrap().screens.insert("t-coder-0".into(), "────────────\n> \n────────────\n".into());
    let mut deps2 = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st2))), Arc::new(NoopMail));
    deps2.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps2.env.insert("HOME".into(), root2.join("home").to_string_lossy().to_string());
    deps2.hc = None;
    deps2.engine_wait_ms_fn = Some(Arc::new(|| 150));
    deps2.new_id_timeout_ms_fn = Some(Arc::new(|| 150));
    deps2.ready_settle_ms_fn = Some(Arc::new(|| 10));
    deps2.poll_ms_fn = Some(Arc::new(|| 10));
    deps2.agy_rearm_timeout_ms = Some(10);
    let call_n2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    deps2.list_engine_session_ids = Some(Arc::new(move |_, _| {
        if call_n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { vec!["sess-g0".into()] } else { vec!["sess-g0".into(), "sess-agy-2".into()] }
    }));
    let tf2 = root2.join("agy-unknown.jsonl");
    std::fs::write(&tf2, "{\"type\":\"UNKNOWN_FORMAT\",\"payload\":\"x\"}\n").unwrap();
    let tf2_c = tf2.clone();
    deps2.resolve_transcript_path = Some(Arc::new(move |_, _, _| Some(tf2_c.clone())));
    let io_c2 = Arc::clone(&io_st2);
    let rd_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    deps2.hc_read = Some(Arc::new(move |term: &str| {
        if term == "t-coder-0" { return "────────────\n> \n────────────\n".into(); }
        let n = rd_n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let sent = io_c2.lock().unwrap().writes.iter().find(|(_, w)| w.contains("LATEST.md")).map(|(_, w)| w.clone());
        if let Some(s) = sent && n >= 2 { format!("{s}\nesc to cancel\n────────────\n> \n────────────\n") }
        else { "────────────\n> \n────────────\n".into() }
    }));
    rotate_lock::write_rotate_lock(root2, "coder", &json!({ "pid": 12345, "phase": "preparing", "role": "coder", "engine": "agy", "oldTerm": "t-coder-0" })).unwrap();
    let g0_2 = RotateTermObs { state: Some("live".into()), fg_argv: "agy".into(), pid: Some(2000), fg_pid: Some(2001), status: Some(json!({"state": "idle"})), cwd: Some(root2.to_string_lossy().to_string()), labels: BTreeMap::from([("codinghub.engine".into(), "agy".into())]), ..Default::default() };
    let out2 = run_same_engine_blue_green(BlueGreenCtx {
        root: root2, role: "coder", old_term: "t-coder-0", engine: "agy", launch_engine: "agy",
        explicit_agent_choice: false, old_native_id: Some("sess-g0"), prior_native_id: Some("sess-g0"),
        g0: &g0_2, extra_args: &[], full_access: true, disable_native: false,
        first_sentence: "Read work/handoffs/coder/LATEST.md now.", rotate_id: "r333332",
        handoff_dir: &handoff2, switch_start_ms: 1_770_000_000_000,
        pre_existing_ids: None, target_profile_id: "", resolved_profile: None, deps: &deps2, on_log: &noop_log(),
    });
    assert!(out2.ok && out2.exit_code == 0, "unrecognized transcript must fall back to screen (esc to cancel): {out2:?}");
}

#[test]
fn s207_i636_claude_session_discovery_isolation() {
    use codinghub_lifecycle::rotate::ListSessionsCtx;
    use codinghub_lifecycle::rotate::surgery::{capture_new_native_id, list_engine_session_ids_default};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cfg = root.join("claude-cfg");
    let target_cwd = root.join("target_proj");
    let sibling_cwd = root.join("sibling_proj");
    let slug = |p: &Path| p.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>();
    let target_dir = cfg.join("projects").join(slug(&target_cwd));
    let sibling_dir = cfg.join("projects").join(slug(&sibling_cwd));
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::create_dir_all(&sibling_dir).unwrap();
    std::fs::create_dir_all(cfg.join("sessions")).unwrap();
    std::fs::write(target_dir.join("sess-target-fg.jsonl"), "{}\n").unwrap();
    std::fs::write(sibling_dir.join("sess-sibling-newer.jsonl"), "{}\n").unwrap();
    std::fs::write(cfg.join("sessions/4242.json"), r#"{"sessionId":"sess-target-fg"}"#).unwrap();

    let io_st = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st.lock().unwrap().terms.insert("t-new".into(), TerminalSnapshot {
        name: Some("t-new".into()), role: "coder".into(), live: true,
        pid: Some(4200), fg_pid: Some(4242), fg_argv: vec!["claude".into()],
        ..Default::default()
    });
    let mut deps = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st))), Arc::new(NoopMail));
    deps.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps.env.insert("CLAUDE_CONFIG_DIR".into(), cfg.to_string_lossy().to_string());
    deps.home_dir = Some(root.join("empty-home"));
    deps.host_home = Some(root.join("empty-home"));
    deps.hc = None;
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 150));
    deps.poll_ms_fn = Some(Arc::new(|| 10));

    let lctx = ListSessionsCtx { cwd: Some(target_cwd.clone()), fg_pid: Some(4242), home: Some(root.join("empty-home")), ..Default::default() };
    let listed = list_engine_session_ids_default("claude", &lctx, &deps);
    assert_eq!(listed, vec!["sess-target-fg".to_string()], "must scope to CLAUDE_CONFIG_DIR/projects/<cwd-slug>");

    // Also add a second unrelated session under the sibling project and verify fg_pid session file wins.
    std::fs::write(sibling_dir.join("sess-sibling-newest.jsonl"), "{}\n").unwrap();
    let cap = capture_new_native_id(&deps, "t-new", "claude", Some("sess-old"), &target_cwd, &noop_log(), None);
    assert!(cap.ok && cap.id.as_deref() == Some("sess-target-fg"), "capture must return exact fg_pid sessionId: {cap:?}");
}

#[test]
fn s207_i633_blue_green_pre_cutover_abort_restores_handoff() {
    use codinghub_lifecycle::rotate::surgery::{ExecSurgeryParams, exec_surgery};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let home = root.join("home");
    let handoff = root.join("work/handoffs/coder");
    let arch = handoff.join("archive");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&arch).unwrap();
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::write(root.join("ledger/roster.md"), ROSTER_TMPL).unwrap();
    std::fs::write(handoff.join("LATEST.md"), "prev latest\n").unwrap();
    std::fs::write(arch.join("INDEX.md"), "prev index\n").unwrap();
    std::fs::write(arch.join("old-keep.md"), "keep old\n").unwrap();
    std::fs::write(handoff.join(".pending-handoff.md"), "## Current\npending subjective\n").unwrap();
    rotate_lock::write_rotate_lock(root, "coder", &json!({
        "pid": std::process::id(), "phase": "preparing", "role": "coder", "engine": "claude",
        "oldTerm": "t-coder-0", "oldNativeId": "sess-old", "mode": "auto"
    })).unwrap();

    let io_st = Arc::new(Mutex::new(SimpleIoState::default()));
    io_st.lock().unwrap().terms.insert("t-coder-0".into(), TerminalSnapshot {
        name: Some("t-coder-0".into()), role: "coder".into(), live: true,
        pid: Some(2000), fg_pid: Some(2001), fg_argv: vec!["claude".into()],
        ..Default::default()
    });
    io_st.lock().unwrap().screens.insert("t-coder-0".into(), "────────────\n❯ \n────────────\n".into());
    let mut deps = RotateDeps::new(Arc::new(SimpleIo(Arc::clone(&io_st))), Arc::new(NoopMail));
    deps.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps.env.insert("HOME".into(), home.to_string_lossy().to_string());
    deps.home_dir = Some(home.clone());
    deps.host_home = Some(home);
    deps.hc = None;
    deps.engine_wait_ms_fn = Some(Arc::new(|| 50));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 50));
    deps.poll_ms_fn = Some(Arc::new(|| 10));
    deps.hc_get = Some(Arc::new(|term: &str| {
        if term == "t-coder-0" {
            RotateTermObs { state: Some("live".into()), fg_argv: "claude".into(), pid: Some(2000), fg_pid: Some(2001), status: Some(json!({"state": "idle"})), cwd: None, ..Default::default() }
        } else {
            RotateTermObs { state: Some("exited".into()), ..Default::default() }
        }
    }));

    let (roster_parsed, member) = resolve_rotate_context(root, "coder").unwrap();
    let lock = rotate_lock::read_rotate_lock(root, "coder").unwrap();
    let out = exec_surgery(&ExecSurgeryParams {
        root: root.to_path_buf(), member, lock,
        hard_fallback: false, full_access: true, target: None,
        mode: Some("M".into()), roster: Some(roster_parsed),
        resolved_profile: None, detached_worker: false,
    }, &deps, &noop_log());
    assert!(!out.ok, "blue-green launch against exited green term must abort: {out:?}");
    assert_eq!(std::fs::read_to_string(handoff.join("LATEST.md")).unwrap(), "prev latest\n");
    assert_eq!(std::fs::read_to_string(arch.join("INDEX.md")).unwrap(), "prev index\n");
    assert_eq!(std::fs::read_to_string(handoff.join(".pending-handoff.md")).unwrap(), "## Current\npending subjective\n");
    let mut arch_names: Vec<String> = std::fs::read_dir(&arch).unwrap().flatten()
        .map(|e| e.file_name().to_string_lossy().to_string()).collect();
    arch_names.sort();
    assert_eq!(arch_names, vec!["INDEX.md".to_string(), "old-keep.md".to_string()], "newly created archive files must be removed on pre-cutover abort");
}

