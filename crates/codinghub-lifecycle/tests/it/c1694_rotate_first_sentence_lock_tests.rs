//! C1694: Real-lock + real-delivery regression tests for SurgeryTerminalGuard
//! self-locking `deliver_and_verify_first_sentence` (both relaunch and in-place `/new`),
//! rotating protection window, foreign-lock safety, and timely retry on transient failure.

use codinghub_lifecycle::rotate::lock::{self as rotate_lock, SurgeryTerminalGuard};
use codinghub_lifecycle::rotate::prepare::{CmdOpts, CmdParams, cmd_exec};
use codinghub_lifecycle::rotate::{
    HcResult, LogFn, NativeIdLookupOutcome, PostInternalOutcome,
    RotateCaller, RotateDeps, RotateTermObs, StopOutcome, StorageInfo,
};
use codinghub_lifecycle::traits::{
    MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest,
    ReadMailResult, TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::is_role_rotating;
use codinghub_mail::courier::{
    build_courier_ctx, rotating_state_safe, CourierCtxOpts, DeliverSystemNowOpts,
};
use codinghub_mail::flow::deliver_system_now;
use codinghub_mail::hc::HcResult as MailHcResult;
use codinghub_mail::pty_lock::PasteOutcome;
use codinghub_mail::steps::identity::{check_gate, CheckGateOpts};
use codinghub_project::roster::{Roster, RosterMember};
use codinghub_rpc_types::lifecycle::RotateSettings;
use codinghub_rpc_types::CoreRpcError;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const VALID_PENDING: &str = "# 会话交接\n\n## 当前目标与精确断点\n修复 C1694 首句自锁。\n\n## 已确认的口头偏好与决策\n不改投递方忽略锁。\n\n## 已改文件与验证现状\nsurgery.rs / lock.rs。\n\n## 走过的死胡同与被否方案\n无。\n\n## 未决问题与硬护栏\n先放锁再投首句，保持旋转态保护。\n";

struct StubTerminalIo;
impl TerminalIo for StubTerminalIo {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(vec![]) }
    fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(None) }
    fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok("❯ \n".into()) }
    fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn send_keys(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome::default())
    }
    fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn set_label(&self, _: &str, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
}

struct StubMailSender;
impl MailSender for StubMailSender {
    fn send_mail(&self, _: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult { mail_id: "m-stub".into() })
    }
    fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
}

#[derive(Default)]
struct SharedPane {
    labels: BTreeMap<String, String>,
    fg_argv: Vec<String>,
    screen_payload: String,
    turn: u64,
    pasted: Vec<String>,
    label_history: Vec<String>,
    keys_sent: Vec<String>,
}

impl SharedPane {
    fn new(fg_argv: &[&str]) -> Arc<Mutex<Self>> {
        let mut labels = BTreeMap::new();
        labels.insert("codinghub.lifecycle".to_string(), "rotating".to_string());
        Arc::new(Mutex::new(Self {
            labels,
            fg_argv: fg_argv.iter().map(|s| s.to_string()).collect(),
            screen_payload: String::new(),
            turn: 0,
            pasted: Vec::new(),
            label_history: Vec::new(),
            keys_sent: Vec::new(),
        }))
    }

    fn render_screen(&self) -> String {
        let rule = "─".repeat(40);
        if self.screen_payload.is_empty() {
            format!("{rule}\n❯\n{rule}\n")
        } else {
            let mut lines = self.screen_payload.lines();
            let first = lines.next().unwrap_or("");
            let mut out = format!("{rule}\n❯ {first}");
            for l in lines { out.push_str("\n  "); out.push_str(l); }
            out.push_str(&format!("\n{rule}\n"));
            out
        }
    }

    fn apply_label_args(&mut self, args: &[String]) {
        self.label_history.push(args.join(" "));
        for arg in args.iter().skip(2) {
            if let Some((k, v)) = arg.split_once('=') {
                if v.is_empty() {
                    self.labels.remove(k);
                } else {
                    self.labels.insert(k.to_string(), v.to_string());
                }
            }
        }
    }

    fn to_hc_obs(&self, cwd: &Path) -> RotateTermObs {
        RotateTermObs {
            error: false,
            state: Some("live".into()),
            address: Some("t-leader".into()),
            name: Some("t-leader".into()),
            pid: Some(std::process::id() as i64),
            fg_pid: Some(std::process::id() as i64),
            cwd: Some(cwd.to_string_lossy().into_owned()),
            fg_argv: self.fg_argv.join(" "),
            argv: self.fg_argv.join(" "),
            labels: self.labels.clone(),
            ..Default::default()
        }
    }

    fn to_hc_get_json(&self, cwd: &Path) -> String {
        let mut labels_map = Map::new();
        for (k, v) in &self.labels {
            labels_map.insert(k.clone(), Value::String(v.clone()));
        }
        json!({
            "address": "t-leader",
            "name": "t-leader",
            "state": "live",
            "agent": "claude-code",
            "cwd": cwd.to_string_lossy(),
            "pid": std::process::id(),
            "foreground": { "pid": std::process::id(), "argv": self.fg_argv },
            "status": { "state": "idle", "app": "claude-code" },
            "turn": self.turn,
            "labels": Value::Object(labels_map),
        })
        .to_string()
    }
}

fn setup_project(dir: &Path) {
    std::fs::create_dir_all(dir.join("ledger")).unwrap();
    std::fs::create_dir_all(dir.join("work/handoffs/leader")).unwrap();
    std::fs::create_dir_all(dir.join("work/mail/leader/queue")).unwrap();
    std::fs::write(
        dir.join("ledger/roster.md"),
        "# roster\n\n## 模式\n\nmode: M\nfull_access: true\nverifier_mode: leader\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | — | — |\n| leader | leader | claude | t-leader | sess-old-1 | — | — | 🟢 | — |\n",
    )
    .unwrap();
    std::fs::write(dir.join("work/handoffs/leader/.pending-handoff.md"), VALID_PENDING).unwrap();
    rotate_lock::write_rotate_lock(
        dir,
        "leader",
        &json!({
            "phase": "preparing",
            "pid": std::process::id(),
            "mode": "auto",
            "oldNativeId": "sess-old-1",
            "hcTerm": "t-leader",
            "engine": "claude",
            "startedAt": codinghub_lifecycle::traits::now_ms() - 5_000,
        }),
    )
    .unwrap();
}

fn build_real_courier(
    root: &Path,
    pane: Arc<Mutex<SharedPane>>,
    env: HashMap<String, String>,
) -> codinghub_mail::courier::CourierCtx {
    let root_p = root.to_path_buf();
    let pane_hc = Arc::clone(&pane);
    let pane_paste = Arc::clone(&pane);
    let root_for_hc = root_p.clone();
    let mut c_env = env;
    c_env.insert("MAIL_RETRY_INTERVAL_MS".into(), "50".into());
    build_courier_ctx(CourierCtxOpts {
        root: Some(root_p.clone()),
        hc: Some(Arc::new(move |args: &[String], _timeout: u64| {
            let ok = |out: String| MailHcResult { status: 0, out, err: String::new(), error: None };
            let mut p = pane_hc.lock().unwrap();
            match args.first().map(String::as_str) {
                Some("get") => ok(p.to_hc_get_json(&root_for_hc)),
                Some("label") => {
                    p.apply_label_args(args);
                    ok(String::new())
                }
                Some("read") => {
                    let txt = p.render_screen();
                    if args.iter().any(|a| a == "--json") {
                        ok(json!({ "text": txt, "complete": true, "cols": 120, "rows": 40 }).to_string())
                    } else {
                        ok(txt)
                    }
                }
                Some("paste-no-enter") => {
                    if let Some(text) = args.get(2) {
                        p.pasted.push(text.clone());
                        p.screen_payload = text.clone();
                    }
                    ok(String::new())
                }
                Some("keys") => {
                    let k = args.iter().skip(2).cloned().collect::<Vec<_>>().join(" ");
                    p.keys_sent.push(k.clone());
                    if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                        p.turn += 1;
                        p.screen_payload.clear();
                    } else if args.iter().any(|a| matches!(a.to_ascii_lowercase().as_str(), "backspace" | "ctrl+u" | "ctrl+c" | "escape" | "esc")) {
                        p.screen_payload.clear();
                    }
                    ok(String::new())
                }
                Some("send") => ok(String::new()),
                _ => ok(String::new()),
            }
        })),
        hc_timeout_ms: Some(2_000),
        hc_write_timeout_ms: Some(2_000),
        log: None,
        breaker: None,
        paste: Some(Arc::new(move |_term: &str, text: &str| {
            let mut p = pane_paste.lock().unwrap();
            p.pasted.push(text.to_string());
            p.screen_payload = text.to_string();
            PasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 120, rows: 40 }
        })),
        now: None,
        sleep: Some(Arc::new(|ms| std::thread::sleep(std::time::Duration::from_millis(ms.min(15))))),
        mail_stuck_remind: None,
        channel_registry: None,
        mail_spec_override: Some(Arc::new(|_| {
            let mut spec = codinghub_mail::config::EngineMailConfig::default();
            spec.channels = vec!["pty".into()];
            spec.retry_wait_ms = 50;
            Some(spec)
        })),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(|r, role, labels| rotating_state_safe(r, role, labels)),
        env: Some(c_env),
    })
}

fn wire_real_rotate_deps(
    root: &Path,
    home: &Path,
    pane: Arc<Mutex<SharedPane>>,
    post_calls: Arc<AtomicUsize>,
    before_post: Option<Arc<dyn Fn(usize, &Arc<Mutex<SharedPane>>) + Send + Sync>>,
) -> RotateDeps {
    let mut deps = RotateDeps::new(Arc::new(StubTerminalIo), Arc::new(StubMailSender));
    deps.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps.env.insert("HOME".into(), home.to_string_lossy().into_owned());
    deps.env.insert("ROTATE_PTY_LOCK_RENEW_MS".into(), "0".into());
    deps.env.insert("ROTATE_MAIL_AWAIT_MS".into(), "400".into());
    deps.env.insert("ROTATE_FIRST_SENTENCE_RETRY_MS".into(), "120".into());
    deps.first_sentence_wait_ms = Some(1_500);
    deps.first_sentence_poll_ms = Some(30);
    deps.sleep_fn = Some(Arc::new(|ms| std::thread::sleep(std::time::Duration::from_millis(ms.clamp(0, 20) as u64))));

    let pane_hc = Arc::clone(&pane);
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        let mut p = pane_hc.lock().unwrap();
        match args.first().map(String::as_str) {
            Some("label") => {
                p.apply_label_args(args);
                HcResult::ok("")
            }
            Some("read") => HcResult::ok(&p.render_screen()),
            _ => HcResult::ok(""),
        }
    }));
    let pane_get = Arc::clone(&pane);
    let root_get = root.to_path_buf();
    deps.hc_get = Some(Arc::new(move |_term: &str| pane_get.lock().unwrap().to_hc_obs(&root_get)));

    // Wire `post_internal` directly into REAL `codinghub_mail::flow::deliver_system_now`!
    let courier = build_real_courier(root, Arc::clone(&pane), deps.env.clone());
    let pane_post = Arc::clone(&pane);
    deps.post_internal = Some(Arc::new(move |body: &Value, _timeout_ms: i64| {
        let n = post_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(cb) = &before_post {
            cb(n, &pane_post);
        }
        let role = body.get("role").and_then(Value::as_str).unwrap_or("");
        let id = body.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let await_ms = body.get("awaitMs").and_then(Value::as_u64).unwrap_or(400);
        let term = body.get("term").and_then(Value::as_str).map(str::to_string);
        let engine = body.get("engine").and_then(Value::as_str).map(str::to_string);
        let opts = DeliverSystemNowOpts {
            await_ms,
            from: "rotate".into(),
            msg_type: Some("rotate_first_sentence".into()),
            engine,
            term,
            enqueued_id: Some(id),
            urgent: true,
            ..Default::default()
        };
        let res = deliver_system_now(&courier, role, "", &opts);
        PostInternalOutcome {
            connected: true,
            status: Some(200),
            body: Some(serde_json::to_value(&res).unwrap()),
            error: None,
        }
    }));

    let pane_stop = Arc::clone(&pane);
    deps.stop_engine = Some(Arc::new(move |_, _| {
        pane_stop.lock().unwrap().fg_argv = vec!["claude".into()];
        StopOutcome { ok: true, new_pid: Some(std::process::id() as i64), ..Default::default() }
    }));
    deps.env.insert("ROTATE_NEWID_TIMEOUT_MS".into(), "2000".into());
    deps.list_engine_session_ids = Some(Arc::new(|_, _| vec!["sess-old-1".into()]));
    deps.measure_session_storage = Some(Arc::new(|_, _| StorageInfo::default()));
    deps.resolve_transcript_path = Some(Arc::new(|_, _, _| None));
    deps.lookup_native_id = Some(Arc::new(|_, _| NativeIdLookupOutcome {
        native_id: Some("sess-new-c1694".into()),
        how: Some("test".into()),
    }));
    deps
}

fn exec_params(root: &Path) -> CmdParams {
    let roster = Roster {
        mode: Some("M".into()),
        full_access: true,
        verifier_mode: "leader".into(),
        members: vec![RosterMember::new("leader", "leader", "codex", "t-leader", "sess-old-1", "—", "—", "local", "🟢", "")],
        ..Default::default()
    };
    CmdParams {
        root: root.to_path_buf(),
        member: roster.members[0].clone(),
        caller: RotateCaller { role: "leader".into(), position: Some("leader".into()), in_hc: true, is_subcli: false, is_external: false },
        opts: CmdOpts { inline: true, engine: Some("claude".into()), ..Default::default() },
        roster,
        worker_nonce: None,
    }
}

fn noop_log() -> LogFn { Arc::new(|_, _| {}) }

#[test]
fn c1694_1_relaunch_path_real_lock_and_real_delivery_not_self_locked() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let pane = SharedPane::new(&["claude", "--resume", "sess-old-1"]);
    let post_calls = Arc::new(AtomicUsize::new(0));
    let deps = wire_real_rotate_deps(&root, &home, Arc::clone(&pane), Arc::clone(&post_calls), None);

    let out = cmd_exec(&exec_params(&root), &deps, &noop_log())
        .expect("relaunch path must release SurgeryTerminalGuard before real first-sentence delivery");
    assert_eq!(out.new_native_id.as_deref(), Some("sess-new-c1694"));
    assert!(!pane.lock().unwrap().pasted.is_empty(), "real PTY delivery must paste first sentence");
    assert!(
        !pane.lock().unwrap().labels.contains_key("codinghub.pty_lock"),
        "pty_lock must be clean after completion: {:?}",
        pane.lock().unwrap().labels
    );
}

#[test]
fn c1694_3_post_release_window_blocks_normal_mail_and_watchdog_revive() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let pane = SharedPane::new(&["claude", "--resume", "sess-new-window"]);
    pane.lock().unwrap().labels.insert("codinghub.lifecycle".into(), "rotating".into());
    rotate_lock::write_rotate_lock(
        &root,
        "leader",
        &json!({ "phase": "switching", "pid": std::process::id(), "blocked": false }),
    )
    .unwrap();
    // Simulate exact post-release window: SurgeryTerminalGuard acquired then dropped (pty_lock cleared),
    // while .rotate.lock + codinghub.lifecycle=rotating remain active.
    let deps = wire_real_rotate_deps(&root, &home, Arc::clone(&pane), Arc::new(AtomicUsize::new(0)), None);
    let guard = SurgeryTerminalGuard::acquire(&deps, "t-leader", "leader").unwrap();
    drop(guard);
    assert!(!pane.lock().unwrap().labels.contains_key("codinghub.pty_lock"));

    // 1) Watchdog sees rotating -> refuses offline revive.
    let labels = pane.lock().unwrap().labels.clone();
    assert_eq!(
        is_role_rotating(&root, "leader", &labels, &RotateSettings::default(), codinghub_lifecycle::traits::now_ms(), Path::new("/proc")),
        Some("rotating"),
        "watchdog must still see rotating after pty_lock release"
    );

    // 2) Normal incoming mail is HELD with hold="rotating" (cannot cut in ahead of first sentence).
    let courier = build_real_courier(&root, Arc::clone(&pane), deps.env.clone());
    let normal_letter = json!({ "id": "m-normal", "from": "supervisor", "to": "leader", "system": false, "type": "notify" });
    let member = RosterMember::new("leader", "leader", "claude", "t-leader", "sess-old-1", "—", "—", "local", "🟢", "");
    let gate_normal = check_gate(
        &courier.identity_ctx(),
        Some(&member),
        &CheckGateOpts { system_only: false, letters: Some(&[normal_letter]), require_screen: false },
    );
    assert_eq!(gate_normal.hold.as_deref(), Some("rotating"), "normal mail must be held during post-release window");

    // 3) Rotate first sentence IS allowed through and delivered cleanly.
    let first = deliver_system_now(
        &courier,
        "leader",
        "[会话新生] 接棒首句",
        &DeliverSystemNowOpts {
            await_ms: 500,
            from: "rotate".into(),
            msg_type: Some("rotate_first_sentence".into()),
            term: Some("t-leader".into()),
            engine: Some("claude".into()),
            urgent: true,
            ..Default::default()
        },
    );
    assert!(
        first.ok,
        "first sentence must pass through rotating window once pty_lock is released: {first:?}, pasted={:?}, keys={:?}, screen={:?}",
        pane.lock().unwrap().pasted,
        pane.lock().unwrap().keys_sent,
        pane.lock().unwrap().render_screen(),
    );
}

#[test]
fn c1694_5_transient_first_delivery_failure_retries_timely_same_letter_id() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let pane = SharedPane::new(&["claude", "--resume", "sess-old-1"]);
    let post_calls = Arc::new(AtomicUsize::new(0));
    let injected_busy = Arc::new(AtomicBool::new(false));
    let injected_c = Arc::clone(&injected_busy);
    // On attempt #1, simulate an external competing pty_lock causing transient lock_busy;
    // clear it right before attempt #2 so timely retry delivers the EXACT same letter!
    let before_post: Arc<dyn Fn(usize, &Arc<Mutex<SharedPane>>) + Send + Sync> = Arc::new(move |n, p| {
        let mut g = p.lock().unwrap();
        if n == 1 {
            injected_c.store(true, Ordering::SeqCst);
            g.labels.insert("codinghub.pty_lock".into(), "other-brief-lock".into());
            g.labels.insert("codinghub.pty_lock_msg".into(), "brief ui lock".into());
            g.labels.insert("codinghub.pty_lock_at".into(), codinghub_lifecycle::traits::now_ms().to_string());
            g.labels.insert("codinghub.pty_lock_ttl".into(), "60000".into());
        } else if g.labels.get("codinghub.pty_lock").map(String::as_str) == Some("other-brief-lock") {
            g.labels.remove("codinghub.pty_lock");
            g.labels.remove("codinghub.pty_lock_msg");
            g.labels.remove("codinghub.pty_lock_at");
            g.labels.remove("codinghub.pty_lock_ttl");
        }
    });
    let deps = wire_real_rotate_deps(&root, &home, Arc::clone(&pane), Arc::clone(&post_calls), Some(before_post));

    let out = cmd_exec(&exec_params(&root), &deps, &noop_log())
        .expect("transient lock_busy on attempt #1 must retry timely and succeed");
    assert_eq!(out.new_native_id.as_deref(), Some("sess-new-c1694"));
    assert!(injected_busy.load(Ordering::SeqCst));
    assert!(post_calls.load(Ordering::SeqCst) >= 2, "must actively retry after transient failure, got {}", post_calls.load(Ordering::SeqCst));
    // Verify ZERO duplicate letters were enqueued in queue/
    let queued = std::fs::read_dir(root.join("work/mail/leader/queue")).unwrap().count();
    assert_eq!(queued, 1, "timely retry must reuse the same letter id without duplicate enqueueing");
}

#[test]
fn c1694_4_post_release_failure_and_drop_never_clears_later_foreign_lock() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let pane = SharedPane::new(&["claude", "--resume", "sess-old-1"]);
    let deps = wire_real_rotate_deps(&root, &home, Arc::clone(&pane), Arc::new(AtomicUsize::new(0)), None);

    // 1) Explicit release() followed by another caller taking pty_lock: Drop must be a no-op!
    {
        let mut guard = SurgeryTerminalGuard::acquire(&deps, "t-leader", "leader").unwrap();
        assert_eq!(pane.lock().unwrap().labels.get("codinghub.pty_lock").map(String::as_str), Some("rotate-surgery"));
        guard.release();
        assert!(!pane.lock().unwrap().labels.contains_key("codinghub.pty_lock"));
        {
            let mut g = pane.lock().unwrap();
            g.labels.insert("codinghub.pty_lock".into(), "mail:leader".into());
            g.labels.insert("codinghub.pty_lock_msg".into(), "later owner".into());
            g.labels.insert("codinghub.pty_lock_at".into(), codinghub_lifecycle::traits::now_ms().to_string());
        }
        let history_before_drop = pane.lock().unwrap().label_history.len();
        drop(guard);
        let g = pane.lock().unwrap();
        assert_eq!(g.label_history.len(), history_before_drop, "Drop after release() must not issue any hc label call");
        assert_eq!(g.labels.get("codinghub.pty_lock").map(String::as_str), Some("mail:leader"), "later foreign lock must stay intact");
    }

    // 2) Delivery failure after release(): lock transitions to blocked=true, lifecycle=rotating_blocked,
    //    and a foreign pty_lock acquired during delivery failure is NEVER wiped when exec_surgery returns!
    let pane2 = SharedPane::new(&["claude", "--resume", "sess-old-1"]);
    let keep_foreign: Arc<dyn Fn(usize, &Arc<Mutex<SharedPane>>) + Send + Sync> = Arc::new(|_, p| {
        let mut g = p.lock().unwrap();
        g.labels.insert("codinghub.pty_lock".into(), "persistent-other".into());
        g.labels.insert("codinghub.pty_lock_msg".into(), "held by other".into());
        g.labels.insert("codinghub.pty_lock_at".into(), codinghub_lifecycle::traits::now_ms().to_string());
        g.labels.insert("codinghub.pty_lock_ttl".into(), "60000".into());
    });
    let mut deps2 = wire_real_rotate_deps(&root, &home, Arc::clone(&pane2), Arc::new(AtomicUsize::new(0)), Some(keep_foreign));
    deps2.first_sentence_wait_ms = Some(250);
    deps2.env.insert("ROTATE_MAIL_AWAIT_MS".into(), "100".into());
    let err = cmd_exec(&exec_params(&root), &deps2, &noop_log()).expect_err("persistent lock_busy must fail surgery");
    assert_eq!(err.code, 7, "failed post-release delivery must exit 7: {err:?}");
    let lk = rotate_lock::read_rotate_lock(&root, "leader").expect("rotate lock kept for intervention");
    assert_eq!(lk.get("blocked").and_then(Value::as_bool), Some(true), "rotate lock must be blocked: {lk:?}");
    assert_eq!(pane2.lock().unwrap().labels.get("codinghub.lifecycle").map(String::as_str), Some("rotating_blocked"));
    assert_eq!(pane2.lock().unwrap().labels.get("codinghub.pty_lock").map(String::as_str), Some("persistent-other"), "exec_surgery return must NOT wipe later foreign pty_lock");
}

#[test]
fn c1704_redeliver_uses_persisted_target_term_avoiding_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(root.join("work/mail/leader/queue")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let pane = SharedPane::new(&["claude", "--resume", "sess-new-c1704"]);
    std::fs::write(
        root.join("work/mail/leader/queue/1700000000000-000000-rotate.json"),
        serde_json::to_string(&json!({ "id": "1700000000000-000000-rotate", "from": "rotate", "to": "leader", "system": true, "type": "rotate_first_sentence", "text": "[会话新生] 接棒", "state": "queued", "targetTerm": "t-leader", "targetEngine": "claude" })).unwrap(),
    ).unwrap();
    let deps = wire_real_rotate_deps(&root, &home, Arc::clone(&pane), Arc::new(AtomicUsize::new(0)), None);
    let opts = codinghub_lifecycle::rotate::DeliverCallOpts { await_ms: 500, from: "rotate".into(), mail_type: Some("rotate_first_sentence".into()), engine: Some("claude".into()), term: Some("leader".into()), urgent: true, ..Default::default() };
    let out = rotate_lock::redeliver_system_letter_prefer_server(&root, "leader", "1700000000000-000000-rotate", "[会话新生] 接棒", &opts, &deps);
    assert!(out.ok, "redeliver must reuse persisted targetTerm t-leader instead of raw opts.term leader: {out:?}");
}

#[test]
fn c1704_uncertain_hold_reason_skips_active_redeliver() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let pane = SharedPane::new(&["claude", "--resume", "sess-old-1"]);
    let post_calls = Arc::new(AtomicUsize::new(0));
    let mut deps = wire_real_rotate_deps(&root, &home, Arc::clone(&pane), Arc::clone(&post_calls), None);
    let (r_c, pc) = (root.clone(), Arc::clone(&post_calls));
    deps.post_internal = Some(Arc::new(move |body, _| {
        pc.fetch_add(1, Ordering::SeqCst);
        if let Some(id) = body.get("id").and_then(Value::as_str) {
            let p = r_c.join("work/mail/leader/queue").join(format!("{id}.json"));
            if let Ok(raw) = std::fs::read_to_string(&p) && let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                v["holdReason"] = json!("submit_uncertain");
                let _ = std::fs::write(&p, serde_json::to_string(&v).unwrap());
            }
        }
        PostInternalOutcome { connected: true, status: Some(200), body: Some(json!({ "ok": false, "state": "queued", "hold": "submit_uncertain" })), error: None }
    }));
    deps.first_sentence_wait_ms = Some(220);
    deps.env.insert("ROTATE_FIRST_SENTENCE_RETRY_MS".into(), "50".into());
    let _ = cmd_exec(&exec_params(&root), &deps, &noop_log());
    assert_eq!(post_calls.load(Ordering::SeqCst), 1, "submit_uncertain must not trigger active redeliver");
}

struct I678Screen { get_json: String, read_res: Result<String, String> }
impl codinghub_mail::steps::screen::ScreenTransport for I678Screen {
    fn run_hc(&self, args: &[String], _t: u64) -> MailHcResult {
        match args.first().map(String::as_str) {
            Some("get") => MailHcResult { status: 0, out: self.get_json.clone(), err: String::new(), error: None },
            Some("read") => match &self.read_res {
                Ok(txt) => MailHcResult { status: 0, out: json!({ "text": txt, "complete": true }).to_string(), err: String::new(), error: None },
                Err(e) => MailHcResult { status: 1, out: String::new(), err: e.clone(), error: Some(e.clone()) },
            },
            _ => MailHcResult { status: 1, out: String::new(), err: "unsupported".into(), error: None },
        }
    }
    fn is_circuit_open(&self, _term: &str) -> bool { false }
    fn sleep_ms(&self, _ms: u64) {}
    fn now_ms(&self) -> i64 { codinghub_lifecycle::traits::now_ms() }
    fn paste_no_enter(&self, _term: &str, _text: &str) -> PasteOutcome { PasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: 0, cols: 120, rows: 40 } }
}
fn i678_force_interrupt_sent(engine: &str, get_json: &str, read_res: Result<&str, &str>) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup_project(&root);
    let _ = rotate_lock::write_rotate_lock(&root, "leader", &json!({ "mode": "force", "oldNativeId": "sess-old-1" }));
    let v: Value = serde_json::from_str(get_json).unwrap();
    let obs = RotateTermObs {
        state: v.get("state").and_then(Value::as_str).map(str::to_string),
        status: v.get("status").cloned().filter(|s| !s.is_null()),
        status_app: v.pointer("/status/app").and_then(Value::as_str).map(str::to_string),
        pid: v.get("pid").and_then(Value::as_i64), fg_pid: v.pointer("/foreground/pid").and_then(Value::as_i64),
        fg_argv: v.pointer("/foreground/argv").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).unwrap_or_default(),
        argv: v.get("argv").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).unwrap_or_default(),
        cwd: v.get("cwd").and_then(Value::as_str).map(str::to_string), address: v.get("address").and_then(Value::as_str).map(str::to_string), name: v.get("name").and_then(Value::as_str).map(str::to_string),
        ..Default::default()
    };
    let (interrupted, mut deps) = (Arc::new(AtomicBool::new(false)), RotateDeps::new(Arc::new(StubTerminalIo), Arc::new(StubMailSender)));
    let (ic, clock) = (Arc::clone(&interrupted), Arc::new(std::sync::atomic::AtomicI64::new(codinghub_lifecycle::traits::now_ms())));
    let (c_now, c_sleep) = (Arc::clone(&clock), Arc::clone(&clock));
    deps.env.extend([("CODINGHUB_TEST".into(), "1".into()), ("HOME".into(), home.to_string_lossy().into_owned()), ("ROTATE_FORCE_INPUT_WAIT_MS".into(), "0".into()), ("ROTATE_NEWID_TIMEOUT_MS".into(), "1".into())]);
    deps.now_fn = Some(Arc::new(move || c_now.load(Ordering::SeqCst))); deps.sleep_fn = Some(Arc::new(move |ms| { c_sleep.fetch_add(ms.max(10), Ordering::SeqCst); }));
    deps.poll_ms_fn = Some(Arc::new(|| 1)); deps.engine_wait_ms_fn = Some(Arc::new(|| 0)); deps.first_sentence_wait_ms = Some(0); deps.force_wait_ms_fn = Some(Arc::new(|| 0));
    deps.hc_get = Some(Arc::new(move |_| obs.clone())); deps.deliver_system_now = Some(Arc::new(|_, _, _, _, _| Default::default()));
    deps.hc = Some(Arc::new(move |args: &[String], _| { if args.first().map(String::as_str) == Some("interrupt") { ic.store(true, Ordering::SeqCst); } HcResult { status: 0, out: String::new(), err: String::new(), error: None } }));
    deps.screen_transport = Some(Arc::new(I678Screen { get_json: get_json.to_string(), read_res: read_res.map(str::to_string).map_err(str::to_string) }));
    deps.stop_engine = Some(Arc::new(|_, _| StopOutcome { ok: false, reason: Some("i678_stub".into()), ..Default::default() })); deps.list_engine_session_ids = Some(Arc::new(|_, _| vec!["sess-old-1".into()]));
    deps.measure_session_storage = Some(Arc::new(|_, _| StorageInfo::default())); deps.resolve_transcript_path = Some(Arc::new(|_, _, _| None)); deps.lookup_native_id = Some(Arc::new(|_, _| NativeIdLookupOutcome::default()));
    let roster = Roster { mode: Some("M".into()), full_access: true, verifier_mode: "leader".into(), members: vec![RosterMember::new("leader", "leader", engine, "t1", "sess-old-1", "—", "—", "local", "🟢", "")], ..Default::default() };
    let params = CmdParams { root, member: roster.members[0].clone(), caller: RotateCaller { role: "leader".into(), position: Some("leader".into()), in_hc: true, is_subcli: false, is_external: false }, opts: CmdOpts { inline: true, ..Default::default() }, roster, worker_nonce: None };
    let _ = codinghub_lifecycle::rotate::prepare::cmd_force_continue(&params, &deps, &noop_log());
    interrupted.load(Ordering::SeqCst)
}
#[test]
fn i678_real_device_samples_and_negatives_gate_force_interrupt() {
    let claude_idle_get = r#"{"address":"t1","argv":["bash","-i"],"cols":200,"created_ms":1798541424114,"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","die_with_parent":false,"exit_code":null,"finished_ms":null,"foreground":{"argv":["/home/user/.local/bin/claude","--model","claude-haiku-4-5-20251001","--effort","low"],"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","name":"claude","pid":2740411},"identity":"ghostty","keep":false,"labels":{"codinghub.dir":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","codinghub.role":"tester","codinghub.seat":"tester"},"name":"e-claude","notify":true,"parent":null,"pid":2740390,"reason":null,"reported":true,"rm":false,"rows":120,"screen":"exact","signal":null,"state":"live","status":{"app":"claude-code","state":"idle"},"status_ms":1798541425927,"template":null,"title":"Claude Code","turn":0}"#;
    let claude_idle_read = "user@host:~/tmp/codinghub-test/s218-item1-QQKjV3/proj$ claude --model claude-haiku-4-5-20251001 --effort low\n ▐▛███▛█   Claude Code v2.1.354\n▝▜██████▀  Haiku 4.5 · Claude Pro\n ▝▝   ▝▝   ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n❯\u{00a0}\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n  ⏸ manual mode on\n";
    let claude_busy_get = r#"{"address":"t1","argv":["bash","-i"],"cols":200,"created_ms":1798541424114,"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","die_with_parent":false,"exit_code":null,"finished_ms":null,"foreground":{"argv":["/home/user/.local/bin/claude","--model","claude-haiku-4-5-20251001","--effort","low"],"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","name":"claude","pid":2740411},"identity":"ghostty","keep":false,"labels":{"codinghub.dir":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","codinghub.role":"tester","codinghub.seat":"tester"},"name":"e-claude","notify":true,"parent":null,"pid":2740390,"reason":null,"reported":true,"rm":false,"rows":120,"screen":"exact","signal":null,"state":"live","status":{"app":"claude-code","state":"working"},"status_ms":1798541566560,"template":null,"title":"Claude Code","turn":0}"#;
    let claude_busy_read = "user@host:~/tmp/codinghub-test/s218-item1-QQKjV3/proj$ claude --model claude-haiku-4-5-20251001 --effort low\n ▐▛███▛█   Claude Code v2.1.354\n▝▜██████▀  Haiku 4.5 · Claude Pro\n ▝▝   ▝▝   ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n\n\n❯ Write a numbered list from 1 to 120 with a 10-word sentence for each item.\n\n* Forging…\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n❯\u{00a0}\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n  ⏸ manual mode on · esc to interrupt\n";
    let codex_idle_get = r#"{"address":"t2","argv":["bash","-i"],"cols":200,"created_ms":1798541427721,"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","die_with_parent":false,"exit_code":null,"finished_ms":null,"foreground":{"argv":["/home/user/.local/bin/codex","-m","gpt-6.2-sol","-c","model_reasoning_effort=low"],"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","name":"codex","pid":2740559},"identity":"ghostty","keep":false,"labels":{"codinghub.dir":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","codinghub.role":"tester","codinghub.seat":"tester"},"name":"e-codex","notify":true,"parent":null,"pid":2740538,"reason":null,"reported":true,"rm":false,"rows":120,"screen":"exact","signal":null,"state":"live","status":{"app":"codex","state":"idle"},"status_ms":1798541434904,"template":null,"title":"proj","turn":0}"#;
    let codex_idle_read = "\n  >_ OpenAI Codex (v0.180.0)\n     ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n\n  To get started, describe a task or try one of these commands:\n\n  /init - create an AGENTS.md file with instructions for Codex\n  /status - show current session configuration\n  /permissions - choose what Codex is allowed to do\n  /model - choose what model and reasoning effort to use\n  /review - review any changes and find issues\n\n  Local  ^x b cycle\n\n  Your 2026 Codex Recap\n\n› Watch now\n  Don\u{2019}t ask again for 2026\n\n  ↑↓ choose · enter select · esc dismiss · type to continue\n\n\n› Ask Codex to do anything\n\n  GPT-6.2 Sol low · ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n  ← for agents · ? for shortcuts                                                                                                                                              ⚠ 2 warnings · f2 to view\n";
    let codex_busy_get = r#"{"address":"t2","argv":["bash","-i"],"cols":200,"created_ms":1798541427721,"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","die_with_parent":false,"exit_code":null,"finished_ms":null,"foreground":{"argv":["/home/user/.local/bin/codex","-m","gpt-6.2-sol","-c","model_reasoning_effort=low"],"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","name":"codex","pid":2740559},"identity":"ghostty","keep":false,"labels":{"codinghub.dir":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","codinghub.role":"tester","codinghub.seat":"tester"},"name":"e-codex","notify":true,"parent":null,"pid":2740538,"reason":null,"reported":true,"rm":false,"rows":120,"screen":"exact","signal":null,"state":"live","status":{"app":"codex","state":"working"},"status_ms":1798541567614,"template":null,"title":"⠴ Write a numbered list from 1 to 120 with a 10... | proj","turn":0}"#;
    let codex_busy_read = "\n  >_ OpenAI Codex (v0.180.0)\n     ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n\n\n› Write a numbered list from 1 to 120 with a 10-word sentence for each item.\n\n• Working (0s • esc to interrupt)\n\n\n› Ask Codex to do anything\n\n  GPT-6.2 Sol low · ~/tmp/codinghub-test/s218-item1-QQKjV3/proj · Write a numbered list from 1 to 120 with a 10-word sentence…\n  ← for agents · ? for shortcuts                                                                                                                                              ⚠ 2 warnings · f2 to view\n";
    let agy_idle_get = r#"{"address":"t3","argv":["bash","-i"],"cols":200,"created_ms":1798541431326,"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","die_with_parent":false,"exit_code":null,"finished_ms":null,"foreground":{"argv":["/home/user/.local/bin/agy"],"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","name":"agy","pid":2740702},"identity":"ghostty","keep":false,"labels":{"codinghub.dir":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","codinghub.role":"tester","codinghub.seat":"tester"},"name":"e-agy","notify":true,"parent":null,"pid":2740680,"reason":null,"reported":true,"rm":false,"rows":120,"screen":"exact","signal":null,"state":"live","status":{"app":"antigravity","state":"idle"},"status_ms":1798541435551,"template":null,"title":"user@host: ~/tmp/codinghub-test/s218-item1-QQKjV3/proj","turn":0}"#;
    let agy_idle_read = "user@host:~/tmp/codinghub-test/s218-item1-QQKjV3/proj$ agy\n\n      ▄▀▀▄        Antigravity CLI 1.6.5\n     ▀▀▀▀▀▀       userxxxxx@example.com (Google AI Ultra)\n    ▀▀▀▀▀▀▀▀      Gemini Neon (Medium)\n   ▄▀▀    ▀▀▄     ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n  ▄▀▀      ▀▀▄\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n? for shortcuts                                                                                                                                                              auto · Gemini Neon · medium\n";
    let agy_busy_get = r#"{"address":"t3","argv":["bash","-i"],"cols":200,"created_ms":1798541431326,"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","die_with_parent":false,"exit_code":null,"finished_ms":null,"foreground":{"argv":["/home/user/.local/bin/agy"],"cwd":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","name":"agy","pid":2740702},"identity":"ghostty","keep":false,"labels":{"codinghub.dir":"/home/user/tmp/codinghub-test/s218-item1-QQKjV3/proj","codinghub.role":"tester","codinghub.seat":"tester"},"name":"e-agy","notify":true,"parent":null,"pid":2740680,"reason":null,"reported":true,"rm":false,"rows":120,"screen":"exact","signal":null,"state":"live","status":{"app":"antigravity","state":"working"},"status_ms":1798541568732,"template":null,"title":"user@host: ~/tmp/codinghub-test/s218-item1-QQKjV3/proj","turn":0}"#;
    let agy_busy_read = "user@host:~/tmp/codinghub-test/s218-item1-QQKjV3/proj$ agy\n\n      ▄▀▀▄        Antigravity CLI 1.6.5\n     ▀▀▀▀▀▀       userxxxxx@example.com (Google AI Ultra)\n    ▀▀▀▀▀▀▀▀      Gemini Neon (Medium)\n   ▄▀▀    ▀▀▄     ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n  ▄▀▀      ▀▀▄\n\n────────────────────────────────────────────────────────────\n> Write a numbered list from 1 to 120 with a 10-word sentence for each item.\n⣷ Generating...\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n>\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\nesc to cancel                                                                                                                                                                auto · Gemini Neon · medium\n";
    let (codex_done_get, codex_null_status_get) = (codex_idle_get.replace(r#""state":"idle""#, r#""state":"done""#), codex_idle_get.replace(r#""status":{"app":"codex","state":"idle"}"#, r#""status":null"#));
    let codex_draft_read = "\n  >_ OpenAI Codex (v0.180.0)\n     ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n\n› [邮局] 你有新信：codinghub mail read 读取 〔通知 n1798544084143-0bd3f3〕\n\n  GPT-6.2 Sol low · ~/tmp/codinghub-test/s218-item1-QQKjV3/proj\n  ← for agents · ? for shortcuts                                                                                                                                              ⚠ 2 warnings · f2 to view\n";
    for (eng, g, r, exp) in [("claude", claude_idle_get, Ok(claude_idle_read), false), ("codex", codex_idle_get, Ok(codex_idle_read), false), ("codex", codex_done_get.as_str(), Ok(codex_idle_read), false), ("codex", codex_idle_get, Ok(codex_draft_read), false), ("agy", agy_idle_get, Ok(agy_idle_read), false), ("claude", claude_busy_get, Ok(claude_busy_read), true), ("codex", codex_busy_get, Ok(codex_busy_read), true), ("agy", agy_busy_get, Ok(agy_busy_read), true)] { assert_eq!(i678_force_interrupt_sent(eng, g, r), exp, "real sample {eng} exp={exp}"); }
    let (non_live, no_status) = (claude_idle_get.replace(r#""state":"live""#, r#""state":"starting""#), claude_idle_get.replace(r#""status":{"app":"claude-code","state":"idle"}"#, r#""status":null"#));
    let (st_blocked, st_hold, st_error) = (claude_idle_get.replace(r#""state":"idle""#, r#""state":"blocked""#), claude_idle_get.replace(r#""state":"idle""#, r#""state":"hold""#), claude_idle_get.replace(r#""state":"idle""#, r#""state":"error""#));
    let (draft_read, folded_read, modal_read, pi_busy_get) = (claude_idle_read.replace("❯\u{00a0}", "❯ unfinished draft"), claude_idle_read.replace("❯\u{00a0}", "❯ [Pasted text #1 +12 lines]"), format!("{claude_idle_read}\nTry new model\nPress enter to confirm\n"), claude_busy_get.replace("claude-code", "pi"));
    assert!(!i678_force_interrupt_sent("claude", claude_idle_get, Ok(draft_read.as_str())), "ordinary draft must skip interrupt");
    assert!(!i678_force_interrupt_sent("claude", st_error.as_str(), Ok(claude_idle_read)), "error status takes old_session_error skip_writing path (prepare.rs:2068-2069)");
    for (label, eng, g, r) in [("non-live", "claude", non_live.as_str(), Ok(claude_idle_read)), ("no-status", "claude", no_status.as_str(), Ok(claude_idle_read)), ("codex-null-status", "codex", codex_null_status_get.as_str(), Ok(codex_idle_read)), ("working-empty", "claude", claude_busy_get, Ok(claude_idle_read)), ("blocked", "claude", st_blocked.as_str(), Ok(claude_idle_read)), ("hold", "claude", st_hold.as_str(), Ok(claude_idle_read)), ("working-draft", "claude", claude_busy_get, Ok(draft_read.as_str())), ("folded-paste", "claude", claude_idle_get, Ok(folded_read.as_str())), ("empty-screen", "claude", claude_idle_get, Ok("")), ("modal", "claude", claude_idle_get, Ok(modal_read.as_str())), ("read-err", "claude", claude_idle_get, Err("read_failed")), ("pi-working", "pi", pi_busy_get.as_str(), Ok(claude_busy_read))] { assert!(i678_force_interrupt_sent(eng, g, r), "negative {label} must send interrupt"); }
}
