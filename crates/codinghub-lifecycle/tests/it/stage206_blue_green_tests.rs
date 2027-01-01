//! Stage 206-S1: same-engine blue-green rotation tests (Priorities 1-5 + extra negatives).

use codinghub_lifecycle::rotate::blue_green::{build_staging_term_name, is_trust_prompt_screen, rebind_seat_term_references};
use codinghub_lifecycle::rotate::{handoff, lock as rotate_lock, DeliverOutcome, RotateCaller, RotateDeps, RotateTermObs, StorageInfo};
use codinghub_lifecycle::rotate::prepare::{CmdOpts, CmdParams, cmd_cancel, cmd_complete, resolve_rotate_context};
use codinghub_lifecycle::rotate::surgery::{ExecSurgeryParams, exec_surgery};
use codinghub_lifecycle::traits::{MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult, TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest};
use codinghub_rpc_types::CoreRpcError;
use codinghub_project::roster::{ParseRosterOptions, parse_roster_with_options_with_env};
use codinghub_project::roster_cutover::{RosterCutoverParams, commit_roster_cutover_with_env};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const VALID_PENDING: &str = "\
---
from_seat: coder
from_engine: claude
old_session_id: sess-old-1
---

## 当前任务
Stage 206-S1 blue-green rotation verification.

## 已完成
- 蓝绿切流实现完成。

## 下一步
- 新终端接手后执行 rotate --complete。
";

const ROSTER_WITH_SUBCLI_AND_ENV: &str = "\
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
| sub-a | leader | t-leader | codex | t-sub-a | 在岗 |
| sub-b | coder | t-coder | codex | t-sub-b | 在岗 |

## 席位环境

| 名字 | 引擎 | 原生会话id | 账号主目录 | 实例目录 |
|---|---|---|---|---|
| leader | claude | sess-leader-1 | ~/.claude-leader | — |
| coder | claude | sess-old-1 | ~/.claude-coder | — |
";

#[derive(Default)]
struct MockState {
    terms: BTreeMap<String, TerminalSnapshot>, writes: Vec<(String, String)>, keys: Vec<(String, String)>,
    stopped: Vec<String>, started: Vec<TerminalStartRequest>, signals: Vec<(i64, String)>, kicks: Vec<String>,
    fail_start: bool, screens: BTreeMap<String, String>, fg_by_term: BTreeMap<String, String>,
    status_by_term: BTreeMap<String, Option<serde_json::Value>>, swallow_first_sentence: bool, last_script_body: String,
}

struct MockIo(Arc<Mutex<MockState>>);

impl TerminalIo for MockIo {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().terms.values().cloned().collect()) }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().terms.get(term).cloned()) }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> { Ok(self.0.lock().unwrap().screens.get(term).cloned().unwrap_or_else(|| "────────────\n❯ \n────────────\n".into())) }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        let mut st = self.0.lock().unwrap(); st.writes.push((term.into(), text.into()));
        let effective = if let Some(rest) = text.strip_prefix("bash '").and_then(|s| s.strip_suffix('\'')) {
            let mut body = std::fs::read_to_string(rest).unwrap_or_default();
            if !body.contains("LATEST.md") {
                if let Some(p) = body.split('\'').find(|s| s.ends_with(".sh") && std::path::Path::new(s).is_file()) {
                    body.push_str(&std::fs::read_to_string(p).unwrap_or_default());
                }
            }
            st.last_script_body = body.clone();
            body
        } else { text.to_string() };
        if !st.swallow_first_sentence && effective.contains("LATEST.md") {
            let eng_def = match st.terms.get(term).and_then(|x| x.labels.get("codinghub.engine")).map(String::as_str) { Some("codex") => "› \n\n", Some("agy") => "────────────\n> \n────────────\n", _ => "────────────\n❯ \n────────────\n" }; let cur = st.screens.get(term).cloned().unwrap_or_else(|| eng_def.into());
            if !cur.contains(&effective) { st.screens.insert(term.into(), format!("{effective}\nThinking...\n{cur}")); }
        }
        Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> { self.0.lock().unwrap().keys.push((term.into(), key.into())); Ok(()) }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> { if let Some(t) = self.0.lock().unwrap().terms.get_mut(term) { t.labels.insert(key.into(), value.into()); } Ok(()) }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut st = self.0.lock().unwrap(); st.started.push(req.clone());
        if st.fail_start { return Err(CoreRpcError::internal("hc start failed")); }
        let name = req.hc_term.clone().unwrap_or_else(|| "rotate-green-1".into());
        let snap = TerminalSnapshot { name: Some(name.clone()), role: req.role.clone(), live: true, pid: Some(2000), fg_pid: Some(2001), fg_argv: vec![st.fg_by_term.get(&name).cloned().unwrap_or_else(|| "claude".into())], labels: req.labels.clone(), ..Default::default() };
        st.terms.insert(name, snap.clone());
        Ok(TerminalStartOutcome { terminal: Some(snap), stdout: String::new(), stderr: String::new(), exit_code: 0 })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> { let mut st = self.0.lock().unwrap(); st.stopped.push(term.into()); st.terms.remove(term); Ok(()) }
}

struct MockMail(Arc<Mutex<MockState>>);

impl MailSender for MockMail {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> { Ok(OutboundMailResult { mail_id: "m-bg".into() }) }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(ReadMailResult::default()) }
    fn kick_mail(&self, _root: &Path, to: &str) -> Result<(), MailSendError> { self.0.lock().unwrap().kicks.push(to.into()); Ok(()) }
}

fn write_file(p: &Path, s: &str) { if let Some(parent) = p.parent() { std::fs::create_dir_all(parent).expect("mkdir"); } std::fs::write(p, s).expect("write"); }

fn noop_log() -> codinghub_lifecycle::rotate::LogFn { Arc::new(|_: &str, _: &str| {}) }

fn make_snap(name: &str, role: &str, engine: &str, old_id: &str) -> TerminalSnapshot {
    let labels = BTreeMap::from([("codinghub.role".into(), role.into()), ("herdr.space".into(), "sp-1".into()), ("herdr.tab".into(), "tab-7".into()), ("codinghub.session".into(), old_id.into()), ("codinghub.engine".into(), engine.into())]);
    TerminalSnapshot { name: Some(name.into()), role: role.into(), live: true, pid: Some(1000), fg_pid: Some(1001), fg_argv: vec![engine.into()], labels, ..Default::default() }
}

fn build_fixture(role: &str, engine: &str, old_term: &str, old_id: &str) -> (tempfile::TempDir, Arc<Mutex<MockState>>, RotateDeps, Arc<AtomicUsize>) {
    let dir = tempfile::tempdir().expect("tempdir"); let root = dir.path();
    std::fs::create_dir_all(root.join("home/.claude-coder")).unwrap(); std::fs::create_dir_all(root.join("home/.claude-leader")).unwrap();
    let roster_text = ROSTER_WITH_SUBCLI_AND_ENV.replace("| coder | coder | claude |", &format!("| coder | coder | {engine} |"));
    write_file(&root.join("ledger/roster.md"), &roster_text); write_file(&handoff::pending_handoff_path(root, role).unwrap(), VALID_PENDING);
    rotate_lock::write_rotate_lock(root, role, &json!({
        "pid": 12345, "phase": "preparing", "role": role, "engine": engine, "oldTerm": old_term, "oldSessionId": old_id
    })).expect("write_rotate_lock"); let st = Arc::new(Mutex::new(MockState::default()));
    st.lock().unwrap().terms.insert(old_term.to_string(), make_snap(old_term, role, engine, old_id));
    let mut deps = RotateDeps::new(Arc::new(MockIo(Arc::clone(&st))), Arc::new(MockMail(Arc::clone(&st))));
    deps.env.insert("CODINGHUB_TEST".to_string(), "1".to_string()); deps.env.insert("HOME".to_string(), root.join("home").to_string_lossy().to_string());
    deps.env.insert("ROTATE_FIRST_SENTENCE_EVIDENCE_WAIT_MS".to_string(), "80".to_string());
    deps.env.insert("ROTATE_RESPONSE_EVIDENCE_WAIT_MS".to_string(), "80".to_string());
    deps.host_home = Some(root.join("home")); deps.engine_wait_ms_fn = Some(Arc::new(|| 150));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 150)); deps.ready_settle_ms_fn = Some(Arc::new(|| 10));
    deps.poll_ms_fn = Some(Arc::new(|| 20));
    let st_get = Arc::clone(&st); let eng_s = engine.to_string();
    deps.hc_get = Some(Arc::new(move |term: &str| {
        let g = st_get.lock().unwrap(); let fg = g.fg_by_term.get(term).cloned().unwrap_or_else(|| eng_s.clone());
        let status = g.status_by_term.get(term).cloned().unwrap_or_else(|| Some(json!({"state": "idle"})));
        let labels = g.terms.get(term).map(|t| t.labels.clone()).unwrap_or_default();
        RotateTermObs { fg_argv: fg, pid: Some(2000), fg_pid: Some(2001), status, labels, ..Default::default() }
    })); let st_read = Arc::clone(&st); let eng_scr = match engine { "codex" => "› \n\n", "agy" => "────────────\n> \n────────────\n", _ => "────────────\n❯ \n────────────\n" }; st.lock().unwrap().screens.insert(old_term.to_string(), eng_scr.to_string());
    deps.hc_read = Some(Arc::new(move |term: &str| st_read.lock().unwrap().screens.get(term).cloned().unwrap_or_else(|| eng_scr.to_string())));
    let st_sig = Arc::clone(&st);
    deps.signal_pid = Some(Arc::new(move |pid: i64, sig: &str| { st_sig.lock().unwrap().signals.push((pid, sig.into())); true }));
    let (id_c, old_s) = (Arc::new(AtomicUsize::new(0)), old_id.to_string());
    deps.list_engine_session_ids = Some(Arc::new(move |_e: &str, _c| if id_c.fetch_add(1, Ordering::SeqCst) == 0 { vec![old_s.clone()] } else { vec![old_s.clone(), "sess-new-bg-1".into()] }));
    deps.measure_session_storage = Some(Arc::new(|_e: &str, _c| StorageInfo::default()));
    deps.stash_old_draft_fn = Some(codinghub_lifecycle::rotate::blue_green::default_stash_old_draft(deps.terminal_io.clone()));
    let deliver_calls = Arc::new(AtomicUsize::new(0)); let dc = Arc::clone(&deliver_calls);
    deps.deliver_system_now = Some(Arc::new(move |_r, _role, _t, _o, _d| { dc.fetch_add(1, Ordering::SeqCst); DeliverOutcome { ok: true, id: Some("m-unused".into()), ..Default::default() } }));
    (dir, st, deps, deliver_calls)
}

fn run_bg(root: &Path, role: &str, engine: &str, old_id: &str, deps: &RotateDeps) -> codinghub_lifecycle::rotate::surgery::ExecSurgeryOutcome {
    let (roster, member) = resolve_rotate_context(root, role).expect("resolve");
    exec_surgery(&ExecSurgeryParams {
        root: root.to_path_buf(), member, lock: json!({ "pid": 12345, "phase": "preparing", "role": role, "engine": engine, "oldSessionId": old_id }),
        hard_fallback: false, full_access: true, target: None, mode: Some("M".to_string()), roster: Some(roster), resolved_profile: None, detached_worker: false,
    }, deps, &noop_log())
}

#[test]
fn p1_pre_cutover_failures_leave_old_untouched() {
    assert!(is_trust_prompt_screen("Do you trust the files in this folder?")); assert!(!is_trust_prompt_screen("claude ready >"));
    for case in ["start_fail", "fg_timeout", "trust_prompt", "quota_wall", "ambiguous_ids", "draft_stash_fail"] {
        let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
        let roster_before = std::fs::read(root.join("ledger/roster.md")).expect("roster before");
        match case {
            "start_fail" => st.lock().unwrap().fail_start = true,
            "fg_timeout" => { deps.hc_get = Some(Arc::new(|_t: &str| RotateTermObs { fg_argv: "bash".into(), pid: Some(2000), fg_pid: Some(2000), status: None, ..Default::default() })); }
            "trust_prompt" => { deps.hc_read = Some(Arc::new(|_t: &str| "Quick safety check: Do you trust the files in this folder?".into())); }
            "quota_wall" => { deps.hc_read = Some(Arc::new(|_t: &str| "You've hit your usage limit. resets at 10pm.".into())); }
            "ambiguous_ids" => { let n = Arc::new(AtomicUsize::new(0)); deps.list_engine_session_ids = Some(Arc::new(move |_e: &str, _c| if n.fetch_add(1, Ordering::SeqCst) == 0 { vec!["sess-old-1".into()] } else { vec!["sess-old-1".into(), "sess-a".into(), "sess-b".into()] })); }
            "draft_stash_fail" => { deps.stash_old_draft_fn = Some(Arc::new(|_r: &Path, _role: &str, _term: &str, _eng: &str| Err("disk full".into()))); }
            _ => unreachable!(),
        }
        let out = run_bg(root, "coder", "claude", "sess-old-1", &deps); assert!(!out.ok && out.exit_code == 7, "{case}: {out:?}");
        assert_eq!(std::fs::read(root.join("ledger/roster.md")).unwrap(), roster_before, "{case}: roster unchanged");
        assert!(rotate_lock::read_rotate_lock(root, "coder").is_none(), "{case}: lock deleted");
        assert!(handoff::pending_handoff_path(root, "coder").unwrap().exists(), "{case}: pending preserved"); let g = st.lock().unwrap();
        assert!(!g.writes.iter().any(|(t, _)| t == "t-coder"), "{case}: 0 writes to t_old");
        assert!(!g.keys.iter().any(|(t, _)| t == "t-coder"), "{case}: 0 keys to t_old");
        assert!(!g.stopped.iter().any(|t| t == "t-coder"), "{case}: t_old never stopped"); assert!(g.signals.is_empty(), "{case}: 0 signals to t_old");
        assert!(rotate_lock::mail_dir(root, "coder").join(".kick").exists(), "{case}: .kick written");
        if case != "start_fail" {
            assert!(g.stopped.iter().any(|t| t.starts_with("coder-r")), "{case}: t_new stopped: {:?}", g.stopped);
        }
    }
}

#[test]
fn p2_first_sentence_typed_directly_to_green_not_mailbox() {
    let (dir, st, deps, deliver_calls) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    let out = run_bg(root, "coder", "claude", "sess-old-1", &deps); assert!(out.ok && out.exit_code == 0, "{out:?}");
    assert_eq!(deliver_calls.load(Ordering::SeqCst), 0, "Erratum #1: deliver_system_now unused");
    assert!(!root.join("work/mail").exists(), "Erratum #1: mailbox spool untouched"); let g = st.lock().unwrap();
    let green_name = g.started[0].hc_term.clone().expect("green term");
    assert!(g.writes.iter().any(|(t, s)| t == &green_name && s.starts_with("bash '") && s.contains(".rotate-launch-")), "launch script sent to green");
    assert!(g.keys.iter().any(|(t, k)| t == &green_name && k == "enter"), "enter sent to green: keys={:?} writes={:?}", g.keys, g.writes);
    assert!(!g.writes.iter().any(|(t, _)| t == "t-coder"), "zero writes to t_old");
    assert!(g.stopped.contains(&"t-coder".to_string()), "t_old stopped after cutover");
}

#[test]
fn p3_complete_race_before_during_abort_and_timeout() {
    let make_caller = || RotateCaller { role: "coder".into(), in_hc: true, position: Some("coder".into()), is_subcli: false, is_external: false };
    // (a) Before cutover -> waits, then cutover finishes -> succeeds
    {
        let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path().to_path_buf();
        let staging = build_staging_term_name("coder", "1700000001"); let mut ssnap = make_snap(&staging, "coder", "claude", "sess-new-bg-1");
        ssnap.labels.insert("codinghub.lifecycle".into(), "rotating".into()); st.lock().unwrap().terms.insert(staging.clone(), ssnap);
        rotate_lock::write_rotate_lock(&root, "coder", &json!({
            "pid": 12345, "phase": "switching", "role": "coder", "engine": "claude",
            "oldTerm": "t-coder", "stagingTerm": staging, "oldSessionId": "sess-old-1"
        })).expect("write_rotate_lock"); deps.caller_hc_term = Some(staging.clone());
        deps.staging_wait_timeout_ms = Some(2_000); deps.staging_poll_interval_ms = Some(30);
        let root_bg = root.clone(); let stg_bg = staging.clone();
        let env_bg = deps.env.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = commit_roster_cutover_with_env(&root_bg, &RosterCutoverParams {
                role: "coder".into(), old_term: "t-coder".into(), new_term: stg_bg.clone(),
                new_native_id: "sess-new-bg-1".into(), engine: Some("claude".into()), ..Default::default()
            }, &env_bg);
            rotate_lock::write_rotate_lock(&root_bg, "coder", &json!({
                "pid": 12345, "phase": "awaiting_new", "role": "coder", "engine": "claude",
                "hcTerm": stg_bg, "oldTerm": "t-coder", "stagingTerm": stg_bg, "oldSessionId": "sess-old-1", "newSessionId": "sess-new-bg-1"
            })).expect("write_rotate_lock"); });
        let (roster, member) = resolve_rotate_context(&root, "coder").unwrap();
        let res = cmd_complete(&CmdParams { root: root.clone(), roster, member, caller: make_caller(), opts: CmdOpts::default(), worker_nonce: None }, &deps, &noop_log());
        handle.join().unwrap(); assert_eq!(res.expect("complete after wait").exit_code, 0);
        assert!(rotate_lock::read_rotate_lock(&root, "coder").is_none());
    }
    // (b) Abort mid-wait (lock deleted) & (c) blocked=true & (d) timeout -> "稍后重试"
    for mode in ["abort", "blocked", "timeout"] {
        let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path().to_path_buf();
        let staging = build_staging_term_name("coder", "1700000002"); let mut ssnap = make_snap(&staging, "coder", "claude", "sess-new-bg-1");
        ssnap.labels.insert("codinghub.lifecycle".into(), "rotating".into()); st.lock().unwrap().terms.insert(staging.clone(), ssnap);
        rotate_lock::write_rotate_lock(&root, "coder", &json!({
            "pid": 12345, "phase": "switching", "role": "coder", "engine": "claude",
            "oldTerm": "t-coder", "stagingTerm": staging, "oldSessionId": "sess-old-1"
        })).expect("write_rotate_lock"); deps.caller_hc_term = Some(staging.clone());
        deps.staging_wait_timeout_ms = Some(150); deps.staging_poll_interval_ms = Some(25);
        let root_bg = root.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(45));
            if mode == "abort" {
                let _ = rotate_lock::delete_rotate_lock(&root_bg, "coder");
            } else if mode == "blocked" {
                rotate_lock::write_rotate_lock(&root_bg, "coder", &json!({
                    "pid": 12345, "phase": "switching", "role": "coder", "blocked": true
                })).expect("write_rotate_lock");
            }
        }); let (roster, member) = resolve_rotate_context(&root, "coder").unwrap();
        let err = cmd_complete(&CmdParams { root: root.clone(), roster, member, caller: make_caller(), opts: CmdOpts::default(), worker_nonce: None }, &deps, &noop_log()).expect_err(mode);
        h.join().unwrap();
        if mode == "timeout" { assert!(err.message.contains("稍后重试"), "timeout message: {}", err.message); }
    }
}

#[test]
fn p4_atomic_roster_cutover_labels_agy_rearm_stuck_rebind_and_orphan_cleanup() {
    // Atomic 3-table cutover + failure leaves roster byte-unchanged
    let dir = tempfile::tempdir().unwrap(); let root = dir.path();
    write_file(&root.join("ledger/roster.md"), ROSTER_WITH_SUBCLI_AND_ENV); let mut env = HashMap::new();
    env.insert("CODINGHUB_TEST".into(), "1".into()); env.insert("HOME".into(), root.join("home").to_string_lossy().to_string());
    let before = std::fs::read(root.join("ledger/roster.md")).unwrap();
    let bad = commit_roster_cutover_with_env(root, &RosterCutoverParams {
        role: "nonexistent".into(), old_term: "t-x".into(), new_term: "t-y".into(),
        new_native_id: "sess-y".into(), ..Default::default()
    }, &env).unwrap(); assert!(!bad.ok);
    assert_eq!(std::fs::read(root.join("ledger/roster.md")).unwrap(), before);
    let ok = commit_roster_cutover_with_env(root, &RosterCutoverParams {
        role: "coder".into(), old_term: "t-coder".into(), new_term: "rotate-coder-9".into(),
        new_native_id: "sess-new-9".into(), engine: Some("claude".into()), ..Default::default()
    }, &env).unwrap(); assert!(ok.ok && ok.matched_member && ok.updated_subcli_rows == 1 && ok.updated_seat_env, "{ok:?}");
    let parsed = parse_roster_with_options_with_env(root, &ParseRosterOptions { include_human: true, ..Default::default() }, &env).unwrap();
    assert_eq!(parsed.members.iter().find(|m| m.name == "coder").unwrap().hc_term.as_deref(), Some("rotate-coder-9"));
    assert_eq!(parsed.subclis.iter().find(|s| s.name == "sub-b").unwrap().parent_term.as_str(), "rotate-coder-9");
    assert_eq!(parsed.seat_envs.iter().find(|s| s.name == "coder").unwrap().native_id, "sess-new-9");

    // Erratum #7: rebind queue targetTerm, .stash term, and work/status/mail-stuck.json
    let mdir = rotate_lock::mail_dir(root, "coder"); write_file(&mdir.join("queue/q1.json"), r#"{"to":"coder","targetTerm":"t-coder"}"#);
    write_file(&mdir.join(".stash/s1.json"), r#"{"term":"t-coder","text":"hi"}"#);
    write_file(&root.join("work/status/mail-stuck.json"), r#"{"v":1,"reminders":[{"key":"k1","event":"stuck","role":"coder","reason":"r","ids":["m1"],"at":1,"via":"hc","term":"t-coder"}]}"#);
    rebind_seat_term_references(root, "coder", "t-coder", &[], "rotate-coder-9");
    assert!(std::fs::read_to_string(mdir.join("queue/q1.json")).unwrap().contains("rotate-coder-9"));
    assert!(std::fs::read_to_string(mdir.join(".stash/s1.json")).unwrap().contains("rotate-coder-9"));
    assert!(std::fs::read_to_string(root.join("work/status/mail-stuck.json")).unwrap().contains("rotate-coder-9"));

    // Erratum #3 (agy watch re-arm) + Erratum #4 (space/tab inherited, no role/session pre-cutover)
    let (dir2, st2, mut deps2, _) = build_fixture("coder", "agy", "t-coder", "sess-old-1");
    deps2.env.insert("CODINGHUB_AGY_WATCH_DIR".into(), dir2.path().join("agy-watch").to_string_lossy().to_string());
    let out = run_bg(dir2.path(), "coder", "agy", "sess-old-1", &deps2); assert!(out.ok, "{out:?}");
    let g2 = st2.lock().unwrap(); let req = &g2.started[0];
    assert_eq!(req.labels.get("herdr.space").map(String::as_str), Some("sp-1")); assert_eq!(req.labels.get("herdr.tab").map(String::as_str), Some("tab-7"));
    assert!(!req.labels.contains_key("codinghub.role"), "Erratum #4: no role label pre-cutover");
    assert!(!req.labels.contains_key("codinghub.session"), "Erratum #4: no session label pre-cutover"); let green = req.hc_term.as_ref().unwrap();
    assert_eq!(g2.terms[green].labels.get("codinghub.role").map(String::as_str), Some("coder"));
    assert!(g2.writes.iter().any(|(t, s)| t == green && (s.contains("IsDaemon=true") || s.contains("WATCH"))), "Erratum #3: agy watch re-arm typed");

    // INV-BG-4: orphan rotate-<seat>-* cleaned on --cancel
    let (dir3, st3, deps3, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1");
    st3.lock().unwrap().terms.insert("rotate-coder-555".into(), make_snap("rotate-coder-555", "coder", "claude", "orphan"));
    rotate_lock::write_rotate_lock(dir3.path(), "coder", &json!({"pid":12345,"phase":"switching","role":"coder","oldTerm":"t-coder","stagingTerm":"rotate-coder-555"})).expect("write lock");
    let (r3, m3) = resolve_rotate_context(dir3.path(), "coder").unwrap();
    cmd_cancel(&CmdParams { root: dir3.path().to_path_buf(), roster: r3, member: m3, caller: RotateCaller::human(), opts: CmdOpts::default(), worker_nonce: None }, &deps3, &noop_log()).unwrap();
    assert!(st3.lock().unwrap().stopped.contains(&"rotate-coder-555".to_string()), "orphan stopped by cancel");
}

#[test]
fn p5_leader_self_rotate_mid_cutover_recovery_and_active_subcli() {
    // Priority 5 + Extra negative #2: rotating leader itself updates ## subcli 父级终端 atomically
    let (dir, st, deps, _) = build_fixture("leader", "claude", "t-leader", "sess-leader-1"); let root = dir.path();
    let out = run_bg(root, "leader", "claude", "sess-leader-1", &deps); assert!(out.ok && out.exit_code == 0, "{out:?}");
    let parsed = parse_roster_with_options_with_env(root, &ParseRosterOptions { include_human: true, ..Default::default() }, &deps.env).unwrap();
    let new_term = parsed.members.iter().find(|m| m.name == "leader").unwrap().hc_term.clone().unwrap();
    assert!(new_term.starts_with("leader-r"), "leader cut over: {new_term}");
    assert_eq!(parsed.subclis.iter().find(|s| s.name == "sub-a").unwrap().parent_term.as_str(), new_term.as_str());
    assert!(st.lock().unwrap().stopped.contains(&"t-leader".to_string())); let (r2, m2) = resolve_rotate_context(root, "leader").unwrap();
    let caller = RotateCaller { role: "leader".into(), in_hc: true, position: Some("leader".into()), is_subcli: false, is_external: false };
    assert_eq!(cmd_complete(&CmdParams { root: root.to_path_buf(), roster: r2, member: m2, caller, opts: CmdOpts::default(), worker_nonce: None }, &deps, &noop_log()).unwrap().exit_code, 0);
    assert!(rotate_lock::read_rotate_lock(root, "leader").is_none());

    // Extra negative #1: core restart mid-cutover recovery via --cancel
    let (dir_r, st_r, deps_r, _) = build_fixture("leader", "claude", "t-leader", "sess-leader-1");
    st_r.lock().unwrap().terms.insert("rotate-leader-999".into(), make_snap("rotate-leader-999", "leader", "claude", "partial"));
    rotate_lock::write_rotate_lock(dir_r.path(), "leader", &json!({
        "pid": 12345, "phase": "switching", "role": "leader", "oldTerm": "t-leader", "stagingTerm": "rotate-leader-999"
    })).expect("write_rotate_lock"); let (rr, mr) = resolve_rotate_context(dir_r.path(), "leader").unwrap();
    assert_eq!(cmd_cancel(&CmdParams { root: dir_r.path().to_path_buf(), roster: rr, member: mr, caller: RotateCaller::human(), opts: CmdOpts::default(), worker_nonce: None }, &deps_r, &noop_log()).unwrap().exit_code, 0);
    assert!(st_r.lock().unwrap().stopped.contains(&"rotate-leader-999".to_string())); assert!(!st_r.lock().unwrap().stopped.contains(&"t-leader".to_string()));
    assert!(rotate_lock::read_rotate_lock(dir_r.path(), "leader").is_none());
}

// --- Round 2 TDD tests (Items 1-7) ---

#[test]
fn r2_1_cleanup_refuses_active_roster_term_and_force_cleans_orphan() {
    // (a) Roster already points to t_new; lock still has old hcTerm + stagingTerm=t_new -> --cancel must NOT stop t_new
    let (dir, st, deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    let t_new = "coder-r111111"; let mut snap_new = make_snap(t_new, "coder", "claude", "sess-new-bg-1");
    snap_new.labels.insert("codinghub.lifecycle".into(), "rotating".into()); st.lock().unwrap().terms.insert(t_new.into(), snap_new);
    commit_roster_cutover_with_env(root, &RosterCutoverParams {
        role: "coder".into(), old_term: "t-coder".into(), new_term: t_new.into(),
        new_native_id: "sess-new-bg-1".into(), engine: Some("claude".into()), ..Default::default()
    }, &deps.env).unwrap();
    rotate_lock::write_rotate_lock(root, "coder", &json!({
        "pid": 12345, "phase": "switching", "role": "coder", "hcTerm": "t-coder", "oldTerm": "t-coder", "stagingTerm": t_new
    })).unwrap(); let (r, m) = resolve_rotate_context(root, "coder").unwrap();
    let _ = cmd_cancel(&CmdParams { root: root.to_path_buf(), roster: r, member: m, caller: RotateCaller::human(), opts: CmdOpts::default(), worker_nonce: None }, &deps, &noop_log());
    assert!(!st.lock().unwrap().stopped.contains(&t_new.to_string()), "must refuse stopping active roster term {t_new}");
}

#[test]
fn r2_2_missing_stash_fn_aborts_and_env_vars_ignored() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    deps.stash_old_draft_fn = None; let out = run_bg(root, "coder", "claude", "sess-old-1", &deps);
    assert!(!out.ok && out.exit_code == 7, "unwired stash_old_draft_fn must abort fail-closed: {out:?}");
    assert!(!st.lock().unwrap().stopped.contains(&"t-coder".to_string()), "t_old kept alive");

    // Env vars HERDR_TERMINAL / OVIS_TERMINAL / CODINGHUB_CALLER_TERM must NOT be read
    deps.env.insert("HERDR_TERMINAL".into(), "coder-r222222".into()); deps.env.insert("OVIS_TERMINAL".into(), "coder-r222222".into());
    deps.env.insert("CODINGHUB_CALLER_TERM".into(), "coder-r222222".into());
    rotate_lock::write_rotate_lock(root, "coder", &json!({
        "pid": 12345, "phase": "switching", "role": "coder", "stagingTerm": "coder-r222222"
    })).unwrap(); let res = codinghub_lifecycle::rotate::blue_green::resolve_staging_caller_complete(root, "coder", &deps).unwrap();
    assert!(res.is_none(), "must not guess caller terminal from env vars");
}

#[test]
fn r2_3_iso_script_untouched_when_roster_cutover_fails() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    let inst_dir = root.join("inst-coder"); let script = inst_dir.join("run-session.sh");
    write_file(&script, "#!/usr/bin/env bash\nexec claude --resume sess-old-1\n");
    st.lock().unwrap().terms.get_mut("t-coder").unwrap().labels.insert("agent_panel.instance_dir".into(), inst_dir.to_string_lossy().to_string());
    deps.stash_old_draft_fn = Some(Arc::new(|_, _, _, _| Ok(None)));
    // Make roster missing coder row right before cutover by removing coder from roster after resolve
    let (roster, member) = resolve_rotate_context(root, "coder").unwrap();
    let broken_roster = ROSTER_WITH_SUBCLI_AND_ENV.replace("| coder | coder | claude | t-coder | sess-old-1 | — | sp-1 | local | 在岗 | |\n", "");
    write_file(&root.join("ledger/roster.md"), &broken_roster);
    let out = exec_surgery(&ExecSurgeryParams {
        root: root.to_path_buf(), member,
        lock: json!({ "pid": 12345, "phase": "preparing", "role": "coder", "engine": "claude", "oldSessionId": "sess-old-1" }),
        hard_fallback: false, full_access: true, target: None, mode: Some("M".into()),
        roster: Some(roster), resolved_profile: None, detached_worker: false, }, &deps, &noop_log()); assert!(!out.ok, "roster cutover must fail");
    let after = std::fs::read_to_string(&script).unwrap();
    assert!(after.contains("sess-old-1") && !after.contains("sess-new-bg-1"), "run-session.sh must stay on old_id: {after}");
}

#[test]
fn r2_4_first_sentence_waits_input_box_and_verifies_submit() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    deps.stash_old_draft_fn = Some(Arc::new(|_, _, _, _| Ok(None)));
    // Screen never draws an input box -> must abort pre-cutover
    deps.hc_read = Some(Arc::new(|_t: &str| "Loading claude...".to_string())); deps.env.insert("ROTATE_FORCE_INPUT_WAIT_MS".into(), "40".into());
    let out = run_bg(root, "coder", "claude", "sess-old-1", &deps); assert!(!out.ok && out.exit_code == 7, "unready input box must abort: {out:?}");
    assert!(!st.lock().unwrap().stopped.contains(&"t-coder".to_string()));
}

#[test]
fn r2_6_blue_green_holds_old_pty_lock_and_releases_on_abort() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    let saw_lock = Arc::new(AtomicUsize::new(0)); let saw_c = Arc::clone(&saw_lock);
    let st_c = Arc::clone(&st);
    deps.stash_old_draft_fn = Some(Arc::new(move |_, _, old_t, _| {
        if st_c.lock().unwrap().terms.get(old_t).and_then(|t| t.labels.get("codinghub.pty_lock")).is_some_and(|v| !v.is_empty()) { saw_c.fetch_add(1, Ordering::SeqCst); }
        Err("force_abort_to_verify_release".into())
    }));
    let out = run_bg(root, "coder", "claude", "sess-old-1", &deps); assert!(!out.ok);
    assert!(saw_lock.load(Ordering::SeqCst) > 0, "t_old must hold pty_lock during blue-green");
    let lock_after = st.lock().unwrap().terms.get("t-coder").and_then(|t| t.labels.get("codinghub.pty_lock")).cloned().unwrap_or_default();
    assert!(lock_after.is_empty(), "pty_lock on t_old must be released on abort: {lock_after:?}");
}


#[test]
fn r2_1b_cutover_roster_resume_finishes_instead_of_rolling_back() {
    let (dir, st, deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    let new_roster = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap().replace("t-coder", "t-green-1");
    std::fs::write(root.join("ledger/roster.md"), new_roster).unwrap();
    let _ = rotate_lock::write_rotate_lock(root, "coder", &json!({ "phase": "cutover_roster", "hcTerm": "t-coder", "oldTerm": "t-coder", "stagingTerm": "t-green-1", "newNativeId": "sess-new-bg-1" }));
    let lock_before = rotate_lock::read_rotate_lock(root, "coder").unwrap();
    let resumed = codinghub_lifecycle::rotate::blue_green::finish_committed_cutover_if_needed(root, "coder", &lock_before, &deps, &noop_log());
    assert!(resumed, "mid-cutover crash after roster write must resume cutover"); let lock_after = rotate_lock::read_rotate_lock(root, "coder").unwrap();
    assert_eq!(lock_after.get("phase").and_then(serde_json::Value::as_str), Some("awaiting_new"));
    assert_eq!(lock_after.get("hcTerm").and_then(serde_json::Value::as_str), Some("t-green-1")); let g = st.lock().unwrap();
    assert!(g.stopped.contains(&"t-coder".to_string()), "old term stopped during resume");
    assert!(!g.stopped.contains(&"t-green-1".to_string()), "new active term NEVER stopped");
}

#[test]
fn r3_first_sentence_passed_via_cli_launch_args_not_typed_separately() {
    let (dir, st, deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1");
    let out = run_bg(dir.path(), "coder", "claude", "sess-old-1", &deps);
    assert!(out.ok, "CLI-arg first sentence launch should succeed: {out:?}");
    let g = st.lock().unwrap();
    let green_writes: Vec<&str> = g.writes.iter().filter(|(t, _)| t != "t-coder").map(|(_, d)| d.as_str()).collect();
    assert_eq!(green_writes.len(), 1, "green terminal must receive ONLY the single launch command (no separate typing); got {green_writes:?}");
    assert!(green_writes[0].starts_with("bash '") && green_writes[0].contains(".rotate-launch-") && !green_writes[0].contains('\n'), "PTY must receive short single-line ephemeral launch script: {}", green_writes[0]);
}

#[test]
fn r2_5_agy_watch_rearm_waits_idle_and_falls_back_on_timeout() {
    let (dir, st, mut deps, _) = build_fixture("coder", "agy", "t-coder", "sess-old-1"); let root = dir.path();
    let obs_n = Arc::new(AtomicUsize::new(0)); let on = Arc::clone(&obs_n);
    let st_get = Arc::clone(&st);
    deps.hc_get = Some(Arc::new(move |t: &str| {
        let g = st_get.lock().unwrap(); let is_new = t != "t-coder";
        let n = if is_new { on.fetch_add(1, Ordering::SeqCst) } else { 0 };
        let status = if is_new && g.writes.len() >= 1 && n < 4 { Some(json!({"state": "working"})) } else { Some(json!({"state": "idle"})) };
        RotateTermObs { name: Some(t.into()), address: Some(t.into()), state: Some("live".into()), status, fg_argv: "agy".into(), pid: Some(2000), fg_pid: Some(2001), cwd: g.terms.get(t).and_then(|x| x.cwd.as_ref().map(|p| p.to_string_lossy().into())), labels: g.terms.get(t).map(|x| x.labels.clone()).unwrap_or_default(), ..Default::default() }
    })); deps.agy_rearm_timeout_ms = Some(500);
    let out = run_bg(root, "coder", "agy", "sess-old-1", &deps); assert!(out.ok, "agy idle rearm should succeed: {out:?}");
    {
        let g = st.lock().unwrap();
        assert!(g.writes.iter().any(|(t, d)| t != "t-coder" && d.contains("IsDaemon=true")), "expected /watch after agy became idle, got {:?}", g.writes);
    }

    let (dir2, st2, mut deps2, _) = build_fixture("coder", "agy", "t-coder", "sess-old-1"); let root2 = dir2.path();
    let st_get2 = Arc::clone(&st2);
    deps2.hc_get = Some(Arc::new(move |t: &str| {
        let g = st_get2.lock().unwrap();
        let status = if t != "t-coder" && g.stopped.iter().any(|s| s == "t-coder") { Some(json!({"state": "working"})) } else { Some(json!({"state": "idle"})) };
        RotateTermObs { name: Some(t.into()), address: Some(t.into()), state: Some("live".into()), status, fg_argv: "agy".into(), pid: Some(2000), fg_pid: Some(2001), cwd: g.terms.get(t).and_then(|x| x.cwd.as_ref().map(|p| p.to_string_lossy().into())), labels: g.terms.get(t).map(|x| x.labels.clone()).unwrap_or_default(), ..Default::default() }
    })); deps2.agy_rearm_timeout_ms = Some(1);
    let out2 = run_bg(root2, "coder", "agy", "sess-old-1", &deps2); assert!(out2.ok, "agy timeout should fall back gracefully without failing cutover: {out2:?}");
    {
        let g = st2.lock().unwrap();
        assert!(!g.writes.iter().any(|(t, d)| t != "t-coder" && d.contains("IsDaemon=true")), "must NOT send /watch while agy is working; got {:?}", g.writes);
    }
    let log_text = std::fs::read_to_string(root2.join("work/handoffs/coder/rotate.log")).unwrap_or_default();
    assert!(log_text.contains("agy_watch_rearm_skipped_timeout"), "expected timeout fallback log, got: {log_text}");
}

#[test]
fn r2_7_rebind_matches_both_terminal_name_and_address() {
    let (dir, _, _, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    let q_dir = rotate_lock::mail_dir(root, "coder").join("queue"); std::fs::create_dir_all(&q_dir).unwrap();
    std::fs::write(q_dir.join("m-addr.json"), json!({"id":"m-addr","to":"coder","targetTerm":"t-addr-42"}).to_string()).unwrap();
    std::fs::write(q_dir.join("m-name.json"), json!({"id":"m-name","to":"coder","targetTerm":"coder-pane-name"}).to_string()).unwrap();
    rebind_seat_term_references(root, "coder", "t-coder", &["coder-pane-name", "t-addr-42"], "rotate-coder-99");
    let m1: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(q_dir.join("m-addr.json")).unwrap()).unwrap();
    let m2: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(q_dir.join("m-name.json")).unwrap()).unwrap();
    assert_eq!(m1.get("targetTerm").and_then(serde_json::Value::as_str), Some("rotate-coder-99"));
    assert_eq!(m2.get("targetTerm").and_then(serde_json::Value::as_str), Some("rotate-coder-99"));
}

#[test]
fn r2_9_bad_launch_cmd_exits_to_shell_fast_fails() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1");
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000)); let cl = Arc::clone(&clock);
    deps.now_fn = Some(Arc::new(move || cl.fetch_add(1_200, Ordering::SeqCst))); deps.engine_wait_ms_fn = Some(Arc::new(|| 120_000));
    let polls = Arc::new(AtomicUsize::new(0)); let pl = Arc::clone(&polls);
    deps.hc_get = Some(Arc::new(move |t: &str| {
        if t != "t-coder" { pl.fetch_add(1, Ordering::SeqCst); }
        RotateTermObs { name: Some(t.into()), address: Some(t.into()), state: Some("live".into()), fg_argv: "bash".into(), pid: Some(2000), fg_pid: Some(2000), ..Default::default() }
    })); let out = run_bg(dir.path(), "coder", "claude", "sess-old-1", &deps);
    assert!(!out.ok && out.reason.as_deref().unwrap_or("").contains("green_engine_exited_to_shell"), "{out:?}");
    assert!(polls.load(Ordering::SeqCst) <= 5, "must fast-fail instead of polling 120s; polls={}", polls.load(Ordering::SeqCst));
    assert!(!st.lock().unwrap().stopped.contains(&"t-coder".to_string()));
}

#[test]
fn r2_10_worker_signal_pre_cutover_aborts_cleanly() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1");
    let ctrl = Arc::new(codinghub_lifecycle::rotate::WorkerSignalController::new()); let c2 = Arc::clone(&ctrl);
    deps.worker_signal = Some(ctrl); deps.stash_old_draft_fn = Some(Arc::new(move |_r: &Path, _role: &str, _t: &str, _e: &str| { c2.request_stop(); Ok(None) }));
    let out = run_bg(dir.path(), "coder", "claude", "sess-old-1", &deps);
    assert!(!out.ok && out.code.as_deref() == Some(codinghub_lifecycle::rotate::WORKER_SIGNAL_ABORT_CODE), "{out:?}"); let g = st.lock().unwrap();
    assert!(!g.stopped.contains(&"t-coder".to_string()), "old term stays alive on pre-cutover signal");
    assert!(g.stopped.iter().any(|t| t != "t-coder"), "green staging term stopped on pre-cutover signal");
}

#[test]
fn r2_11_labels_carried_and_profile_updated() {
    let (dir, st, deps, _) = build_fixture("coder", "agy", "t-coder", "sess-old-1");
    {
        let mut g = st.lock().unwrap(); let l = &mut g.terms.get_mut("t-coder").unwrap().labels;
        for (k, v) in [("agent_panel.managed", "1"), ("agent_panel.profile_id", "prof-a"), ("agent_panel.profile_name", "Alpha"), ("agent_panel.agent", "agy"), ("codinghub.agy_home", "/home/agy-a"), ("codinghub.engine", "agy")] {
            l.insert(k.into(), v.into());
        }
    }
    let out = run_bg(dir.path(), "coder", "agy", "sess-old-1", &deps); assert!(out.ok, "{out:?}");
    let g = st.lock().unwrap(); let new_term = g.started.last().unwrap().hc_term.clone().unwrap();
    let nl = &g.terms.get(&new_term).unwrap().labels;
    for (k, v) in [("agent_panel.managed", "1"), ("agent_panel.profile_id", "prof-a"), ("agent_panel.profile_name", "Alpha"), ("agent_panel.agent", "agy"), ("codinghub.agy_home", "/home/agy-a"), ("codinghub.engine", "agy")] {
        assert_eq!(nl.get(k).map(String::as_str), Some(v), "label {k} missing on {new_term}: {nl:?}");
    }
}

#[test]
fn r2_12_roster_cutover_preserves_empty_seat_env_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap(); let root = dir.path();
    let before = "# Roster\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id |\n|---|---|---|---|---|\n| coder | supervisor | claude | t-coder | sess-old-1 |\n\n## 席位环境\n| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |\n|---|---|---|---|---|\n\n<!-- keep-footer-exact -->\n";
    std::fs::create_dir_all(root.join("ledger")).unwrap(); std::fs::write(root.join("ledger/roster.md"), before).unwrap();
    let env = HashMap::from([("HOME".to_string(), root.join("home").to_string_lossy().to_string())]);
    let res = codinghub_project::roster_cutover::commit_roster_cutover_with_env(
        root,
        &codinghub_project::roster_cutover::RosterCutoverParams {
            role: "coder".into(), old_term: "t-coder".into(), new_term: "coder-r123456".into(),
            new_native_id: "sess-new-1".into(), engine: None, seat_env: None, home_dir: Some(root.to_path_buf()),
        },
        &env,
    ).unwrap(); assert!(res.ok, "{res:?}");
    let after = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap();
    let expected = before.replace("| t-coder | sess-old-1 |", "| coder-r123456 | sess-new-1 |");
    assert_eq!(after, expected, "ONLY target cells may change; empty 席位环境 table must remain byte-for-byte identical");
}

#[test]
fn r2_13_iso_agy_seat_triggers_watch_rearm() {
    let (dir, st, mut deps, _) = build_fixture("coder", "agy", "t-coder", "sess-old-1"); let root = dir.path();
    let inst_dir = root.join("iso-agy"); std::fs::create_dir_all(&inst_dir).unwrap();
    let script = inst_dir.join("run-session.sh"); std::fs::write(&script, "#!/bin/sh\nexec agy --resume sess-old-1\n").unwrap();
    st.lock().unwrap().terms.get_mut("t-coder").unwrap().labels.insert("agent_panel.instance_dir".into(), inst_dir.to_string_lossy().into_owned());
    deps.agy_rearm_timeout_ms = Some(500); let out = run_bg(root, "coder", "agy", "sess-old-1", &deps);
    assert!(out.ok, "{out:?}"); let g = st.lock().unwrap();
    assert!(g.writes.iter().any(|(t, d)| t != "t-coder" && d.contains("IsDaemon=true")),
        "isolated-instance agy seat must trigger watch re-arm; writes={:?}", g.writes);
}

// --- Round 2-final TDD tests (Requirement #4: positive evidence, modal guard, prod bypass lock) ---

#[test]
fn r2_final_prod_path_cannot_hit_blank_screen_bypass() {
    let (dir, st, mut deps, _) = build_fixture("coder", "claude", "t-coder", "sess-old-1"); let root = dir.path();
    deps.env.remove("CODINGHUB_TEST"); deps.first_sentence_wait_ms = Some(0);
    deps.env.insert("HC_BIN".into(), "/usr/bin/true".into()); deps.env.insert("ROTATE_FORCE_INPUT_WAIT_MS".into(), "40".into());
    deps.hc_read = Some(Arc::new(|_t: &str| String::new()));
    let roster_before = std::fs::read(root.join("ledger/roster.md")).unwrap();
    let out = run_bg(root, "coder", "claude", "sess-old-1", &deps);
    assert!(!out.ok && out.exit_code == 7, "prod path with blank screen must NEVER bypass: {out:?}");
    assert_eq!(std::fs::read(root.join("ledger/roster.md")).unwrap(), roster_before);
    let g = st.lock().unwrap();
    assert!(!g.stopped.contains(&"t-coder".to_string()) && g.stopped.iter().any(|t| t != "t-coder"));
    assert!(!g.writes.iter().any(|(_, w)| w.contains("LATEST.md")), "must NOT type onto blank screen");
}

#[test]
fn r2_final_modal_blocks_input_all_three_engines() {
    for (engine, modal_screen) in [
        ("claude", "Update available\n1. Upgrade now\n2. Skip for now\nSelect an option to continue"),
        ("codex", "Model gpt-5.6-sol has been deprecated.\n› 1. Try new model (gpt-5.7)\n  2. Keep current model\nPress enter to confirm"),
        ("agy", "模型已退役：请切换推荐模型\n1. 切换新模型\n2. 保持原模型\n按回车确认"),
    ] {
        let (dir, st, mut deps, _) = build_fixture("coder", engine, "t-coder", "sess-old-1"); let root = dir.path();
        let roster_before = std::fs::read(root.join("ledger/roster.md")).unwrap();
        deps.env.insert("ROTATE_FORCE_INPUT_WAIT_MS".into(), "40".into());
        let ms = modal_screen.to_string(); deps.hc_read = Some(Arc::new(move |_t: &str| ms.clone()));
        let out = run_bg(root, "coder", engine, "sess-old-1", &deps);
        assert!(!out.ok && out.exit_code == 7, "{engine} modal must abort: {out:?}");
        assert_eq!(std::fs::read(root.join("ledger/roster.md")).unwrap(), roster_before, "{engine} roster unchanged");
        let g = st.lock().unwrap();
        assert!(!g.stopped.contains(&"t-coder".to_string()) && g.stopped.iter().any(|t| t != "t-coder"), "{engine} terms");
        assert!(!g.writes.iter().any(|(_, w)| w.contains("LATEST.md")) && g.keys.len() <= 1, "{engine} must NOT type/enter modal");
        let log = std::fs::read_to_string(root.join("work/handoffs/coder/rotate.log")).unwrap_or_default();
        assert!(log.contains(modal_screen.lines().last().unwrap()), "{engine} rotate.log must record screen tail: {log}");
    }
}

#[test]
fn r2_final_first_sentence_swallowed_empty_box_all_three_engines() {
    for engine in ["claude", "codex", "agy"] {
        let (dir, st, mut deps, _) = build_fixture("coder", engine, "t-coder", "sess-old-1"); let root = dir.path();
        st.lock().unwrap().swallow_first_sentence = true;
        deps.env.insert("ROTATE_FIRST_SENTENCE_EVIDENCE_WAIT_MS".into(), "40".into());
        let roster_before = std::fs::read(root.join("ledger/roster.md")).unwrap();
        let out = run_bg(root, "coder", engine, "sess-old-1", &deps);
        assert!(!out.ok && out.exit_code == 7, "{engine} swallowed first sentence must abort: {out:?}");
        assert_eq!(std::fs::read(root.join("ledger/roster.md")).unwrap(), roster_before, "{engine} roster unchanged");
        let g = st.lock().unwrap();
        assert!(!g.stopped.contains(&"t-coder".to_string()) && g.stopped.iter().any(|t| t != "t-coder"), "{engine} terms");
    }
}

#[test]
fn r2_final_session_file_exists_without_user_message_all_three_engines() {
    for (engine, other_user_jsonl) in [
        ("claude", "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"unrelated prompt\"}}\n"),
        ("codex", "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"unrelated prompt\"}}\n"),
        ("agy", "{\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"content\":\"unrelated prompt\"}\n"),
    ] {
        let (dir, st, mut deps, _) = build_fixture("coder", engine, "t-coder", "sess-old-1"); let root = dir.path();
        let tf = root.join(format!("transcript-{engine}.jsonl")); std::fs::write(&tf, other_user_jsonl).unwrap();
        let tf_c = tf.clone(); deps.resolve_transcript_path = Some(Arc::new(move |_e: &str, _id: &str, _ctx| Some(tf_c.clone())));
        deps.env.insert("ROTATE_FIRST_SENTENCE_EVIDENCE_WAIT_MS".into(), "40".into());
        let roster_before = std::fs::read(root.join("ledger/roster.md")).unwrap();
        let out = run_bg(root, "coder", engine, "sess-old-1", &deps);
        assert!(!out.ok && out.exit_code == 7 && out.reason.as_deref().unwrap_or("").contains("transcript_missing_user_message"), "{engine}: {out:?}");
        assert_eq!(std::fs::read(root.join("ledger/roster.md")).unwrap(), roster_before, "{engine} roster unchanged");
        let g = st.lock().unwrap();
        assert!(!g.stopped.contains(&"t-coder".to_string()) && g.stopped.iter().any(|t| t != "t-coder"), "{engine} terms");
    }
}

#[test]
fn r2_final_transcript_user_message_confirms_delivery_all_three_engines() {
    for engine in ["claude", "codex", "agy"] {
        let (dir, st, mut deps, _) = build_fixture("coder", engine, "t-coder", "sess-old-1"); let root = dir.path();
        st.lock().unwrap().swallow_first_sentence = true;
        let tf = root.join(format!("transcript-ok-{engine}.jsonl"));
        let (tf_c, st_c, eng_s) = (tf.clone(), Arc::clone(&st), engine.to_string());
        deps.resolve_transcript_path = Some(Arc::new(move |_e: &str, _id: &str, _ctx| {
            let sent = st_c.lock().unwrap().last_script_body.clone();
            let line = match eng_s.as_str() {
                "claude" => json!({"type": "user", "message": {"role": "user", "content": sent}}).to_string(),
                "codex" => json!({"type": "event_msg", "payload": {"type": "user_message", "message": sent}}).to_string(),
                _ => json!({"type": "USER_INPUT", "source": "USER_EXPLICIT", "content": sent}).to_string(),
            };
            let resp = match eng_s.as_str() {
                "claude" => json!({"type": "assistant", "message": {"role": "assistant", "content": "ok reading LATEST.md"}}).to_string(),
                "codex" => json!({"type": "event_msg", "payload": {"type": "agent_message", "message": "ok reading"}}).to_string(),
                _ => json!({"type": "ASSISTANT_RESPONSE", "content": "ok reading"}).to_string(),
            };
            std::fs::write(&tf_c, format!("{line}\n{resp}\n")).unwrap(); Some(tf_c.clone())
        }));
        deps.agy_rearm_timeout_ms = Some(10);
        let out = run_bg(root, "coder", engine, "sess-old-1", &deps);
        assert!(out.ok && out.exit_code == 0, "{engine} transcript with user message should pass: {out:?}");
    }
}

