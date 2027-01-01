//! Stage 197 S3 (T855) red-first negative & regression tests.
//! Covers Errata 1-4 and S3 requirements:
//! 1. leader over-threshold never triggers auto-rotate/hold (reminder only)
//! 2. revive refuses keyboard reset & launch command when live agent is present or state uncertain
//! 3. cmd_complete rejects other seats and mismatched session IDs; allows matching self
//! 4. collect_over_thresholds unconditionally emits busy over-threshold seats (ratio >= 1.0)
//! 5. verify_engine_startup fails honestly when pane remains idle shell

use codinghub_lifecycle::revive::{
    SendShellOptions, send_shell_command_clean,
};
use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{CmdOpts, CmdParams, cmd_complete};
use codinghub_lifecycle::rotate::{LogFn, RotateCaller, RotateDeps};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::collect_over_thresholds;
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_project::roster::RosterMember;
use codinghub_project::rotate_overlimit::update_rotate_overlimit_state;
use codinghub_rpc_types::CoreRpcError;
use codinghub_rpc_types::lifecycle::RotateOverlimitSeat;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct RecordingTerminalIo {
    snapshot: Mutex<Option<TerminalSnapshot>>,
    writes: Mutex<Vec<(String, String)>>,
    keys: Mutex<Vec<(String, String)>>,
}

impl TerminalIo for RecordingTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snapshot.lock().unwrap().clone())
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Ok(String::new())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes
            .lock()
            .unwrap()
            .push((term.to_string(), text.to_string()));
        Ok(())
    }
    fn send_keys(&self, term: &str, keys: &str) -> Result<(), CoreRpcError> {
        self.keys
            .lock()
            .unwrap()
            .push((term.to_string(), keys.to_string()));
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
    fn set_label(
        &self,
        _term: &str,
        _key: &str,
        _value: &str,
    ) -> Result<(), CoreRpcError> {
        Ok(())
    }
}

#[derive(Default)]
struct StubMailSender;

impl MailSender for StubMailSender {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "m-1".to_string(),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

fn write_roster(root: &Path) {
    let roster = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::write(root.join("ledger/roster.md"), roster).unwrap();
}

#[test]
fn t855_neg_revive_refuses_reset_and_launch_when_live_agent_present() {
    let io = RecordingTerminalIo::default();
    *io.snapshot.lock().unwrap() = Some(TerminalSnapshot {
        hc_term: "t-sup".to_string(),
        live: true,
        state: Some("live".to_string()),
        status_app: Some("claude".to_string()),
        fg_argv: vec!["claude".to_string(), "--resume".to_string(), "sess-1".to_string()],
        ..Default::default()
    });
    let reset_called = Arc::new(Mutex::new(false));
    let rc = reset_called.clone();
    let keys_called = Arc::new(Mutex::new(false));
    let kc = keys_called.clone();
    let opts = SendShellOptions {
        shell_pid: Some(12345),
        skip_keys: Some(false),
        reset_pty: Some(Arc::new(move |_| {
            *rc.lock().unwrap() = true;
        })),
        send_keys: Some(Arc::new(move |_, _| {
            *kc.lock().unwrap() = true;
        })),
        ..Default::default()
    };
    let res = send_shell_command_clean("t-sup", "codex resume sess-1", &io, &opts);
    assert_ne!(res.status, 0, "must refuse when live agent is present in pane");
    assert!(!*reset_called.lock().unwrap(), "must NOT send PTY reset when live agent is present");
    assert!(!*keys_called.lock().unwrap(), "must NOT send ctrl+c when live agent is present");
    assert!(io.writes.lock().unwrap().is_empty(), "must NOT write launch command when live agent is present");
}

#[test]
fn t855_neg_cmd_complete_blocked_self_only_and_matching_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);

    let io = Arc::new(RecordingTerminalIo::default());
    let mut labels = BTreeMap::new();
    labels.insert("codinghub.lifecycle".to_string(), "rotating_blocked".to_string());
    labels.insert("agent_panel.session_id".to_string(), "sess-new-42".to_string());
    *io.snapshot.lock().unwrap() = Some(TerminalSnapshot {
        hc_term: "t-sup".to_string(),
        live: true,
        state: Some("live".to_string()),
        labels,
        fg_argv: vec!["codex".to_string(), "resume".to_string(), "sess-new-42".to_string()],
        ..Default::default()
    });

    let _ = rotate_lock::write_rotate_lock(
        root,
        "supervisor",
        &json!({
            "pid": 1234,
            "role": "supervisor",
            "phase": "switching",
            "blocked": true,
            "reason": "first_sentence_undelivered:timeout",
            "oldNativeId": "sess-sup",
            "newNativeId": "sess-new-42",
            "engine": "codex"
        }),
    );

    let mut deps = RotateDeps::new(io.clone(), Arc::new(StubMailSender));
    deps.env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
    let member = RosterMember::new(
        "supervisor", "supervisor", "codex", "t-sup", "sess-sup", "—", "—", "local", "在岗", "",
    );
    let noop_log: LogFn = Arc::new(|_: &str, _: &str| {});

    // 1) Another seat (leader) CANNOT complete supervisor's blocked rotate
    let other_err = cmd_complete(
        &CmdParams {
            root: root.to_path_buf(),
            member: member.clone(),
            caller: RotateCaller {
                role: "leader".to_string(),
                position: Some("leader".to_string()),
                in_hc: true,
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(other_err.is_err(), "other seat must be rejected");
    assert_eq!(other_err.unwrap_err().code, 4);

    // 2) Self with MISMATCHED live session ID CANNOT complete
    {
        let mut snap = io.snapshot.lock().unwrap();
        let s = snap.as_mut().unwrap();
        s.labels.insert("agent_panel.session_id".to_string(), "sess-wrong-99".to_string());
        s.fg_argv = vec!["codex".to_string(), "resume".to_string(), "sess-wrong-99".to_string()];
    }
    let mismatch_err = cmd_complete(
        &CmdParams {
            root: root.to_path_buf(),
            member: member.clone(),
            caller: RotateCaller {
                role: "supervisor".to_string(),
                position: Some("supervisor".to_string()),
                in_hc: true,
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(mismatch_err.is_err(), "mismatched live session must be rejected");
    assert_eq!(mismatch_err.unwrap_err().code, 4);

    // 3) Self with MATCHING live session ID SUCCEEDS
    {
        let mut snap = io.snapshot.lock().unwrap();
        let s = snap.as_mut().unwrap();
        s.labels.insert("agent_panel.session_id".to_string(), "sess-new-42".to_string());
        s.fg_argv = vec!["codex".to_string(), "resume".to_string(), "sess-new-42".to_string()];
    }
    let ok_res = cmd_complete(
        &CmdParams {
            root: root.to_path_buf(),
            member,
            caller: RotateCaller {
                role: "supervisor".to_string(),
                position: Some("supervisor".to_string()),
                in_hc: true,
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(ok_res.is_ok(), "matching self must be allowed to self-complete: {ok_res:?}");
}

#[test]
fn t855_neg_busy_seat_always_emitted_in_collect_over_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj-a");
    write_roster(&root);

    let reg_path = dir.path().join("registry.json");
    std::fs::write(
        &reg_path,
        json!({ "projects": [{ "dir": root.to_string_lossy() }] }).to_string(),
    )
    .unwrap();
    let settings_path = dir.path().join("rotate-settings.json");

    // Busy seat with last_ratio = 1.25, tier = "require", require_sent_at_ms = None
    update_rotate_overlimit_state(&root, |s| {
        s.seats.insert(
            "leader".to_string(),
            RotateOverlimitSeat {
                role: "leader".to_string(),
                position: "leader".to_string(),
                bound_native_id: Some(Some("sess-leader".to_string())),
                threshold_bytes: 16 * 1024 * 1024,
                require_bytes: 17 * 1024 * 1024,
                last_measured_bytes: 20 * 1024 * 1024,
                last_ratio: 1.25,
                metric_label: "20.0 MB".to_string(),
                tier: "require".to_string(),
                observed_busy_at_ms: Some(Some(1_700_000_000_000)),
                advise_sent_at_ms: Some(None),
                require_letter_id: Some(None),
                require_sent_at_ms: Some(None),
                require_delivered_at_ms: Some(None),
                leader_notified_at_ms: Some(None),
                hold_active: false,
                exempt_hold: true,
                extra: Default::default(),
            },
        );
    });

    let io: Arc<dyn TerminalIo> = Arc::new(RecordingTerminalIo::default());
    let mail: Arc<dyn MailSender> = Arc::new(StubMailSender);
    let env: HashMap<String, String> = HashMap::new();
    let items = collect_over_thresholds(&reg_path, &env, 1_700_000_005_000, &settings_path, &io, &mail);
    assert!(
        items.iter().any(|it| it.role.as_ref().and_then(|r| r.as_deref()) == Some("leader")),
        "busy over-threshold seat must be unconditionally emitted even when require_sent_at_ms is None: {items:?}"
    );
}

#[test]
fn t855_revive_refuses_when_terminal_state_uncertain() {
    let io = RecordingTerminalIo::default();
    // snapshot is None -> uncertain terminal state
    let reset_called = Arc::new(Mutex::new(false));
    let rc = reset_called.clone();
    let opts = SendShellOptions {
        shell_pid: Some(12345),
        skip_keys: Some(false),
        require_no_live_agent: true,
        reset_pty: Some(Arc::new(move |_| {
            *rc.lock().unwrap() = true;
        })),
        ..Default::default()
    };
    let res = send_shell_command_clean("t-sup", "codex resume sess-1", &io, &opts);
    assert_ne!(res.status, 0, "must fail-closed when terminal state is uncertain");
    assert!(!*reset_called.lock().unwrap(), "must NOT reset PTY when uncertain");
    assert!(io.writes.lock().unwrap().is_empty(), "must NOT write launch cmd when uncertain");
}

#[test]
fn t855_mem_available_ratio_gate() {
    let dir = tempfile::tempdir().unwrap();
    let low = dir.path().join("proc-low");
    std::fs::create_dir_all(&low).unwrap();
    std::fs::write(&low.join("meminfo"), "MemTotal:       16000000 kB\nMemAvailable:    3200000 kB\n").unwrap();
    assert!(!codinghub_lifecycle::watchdog::mem_available_ratio_at_least(&low, 0.25));

    let ok = dir.path().join("proc-ok");
    std::fs::create_dir_all(&ok).unwrap();
    std::fs::write(&ok.join("meminfo"), "MemTotal:       16000000 kB\nMemAvailable:    4800000 kB\n").unwrap();
    assert!(codinghub_lifecycle::watchdog::mem_available_ratio_at_least(&ok, 0.25));
}

#[derive(Default)]
struct C1680TerminalIo {
    snaps: Mutex<HashMap<String, Result<Option<TerminalSnapshot>, String>>>,
    list_err: Mutex<Option<String>>,
    writes: Mutex<Vec<(String, String)>>,
    keys: Mutex<Vec<(String, String)>>,
    stops: Mutex<Vec<String>>,
    starts: Mutex<Vec<String>>,
}

impl TerminalIo for C1680TerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        if let Some(err) = self.list_err.lock().unwrap().clone() {
            return Err(CoreRpcError::internal(err));
        }
        Ok(self
            .snaps
            .lock()
            .unwrap()
            .values()
            .filter_map(|r| r.as_ref().ok().and_then(|o| o.clone()))
            .collect())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        match self.snaps.lock().unwrap().get(term).cloned() {
            Some(Ok(v)) => Ok(v),
            Some(Err(e)) => Err(CoreRpcError::internal(e)),
            None => Ok(None),
        }
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Ok(String::new())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes.lock().unwrap().push((term.to_string(), text.to_string()));
        Ok(())
    }
    fn send_keys(&self, term: &str, keys: &str) -> Result<(), CoreRpcError> {
        self.keys.lock().unwrap().push((term.to_string(), keys.to_string()));
        Ok(())
    }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        self.starts.lock().unwrap().push(req.role.clone());
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                hc_term: format!("new-{}", req.role),
                address: Some(format!("new-{}", req.role)),
                live: true,
                state: Some("live".to_string()),
                ..Default::default()
            }),
            exit_code: 0,
            ..Default::default()
        })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.stops.lock().unwrap().push(term.to_string());
        Ok(())
    }
    fn set_label(&self, _term: &str, _key: &str, _value: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
}

#[derive(Default)]
struct StubSeatStateSource;
impl codinghub_lifecycle::traits::SeatStateSource for StubSeatStateSource {
    fn list_seat_states(&self, _project_root: &Path) -> Result<Vec<serde_json::Value>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(&self, _project_root: &Path, _role: &str) -> Result<Option<serde_json::Value>, CoreRpcError> {
        Ok(None)
    }
}

fn c1680_make_heal_obs(member: RosterMember, g: codinghub_lifecycle::watchdog::TerminalObservation) -> codinghub_lifecycle::revive::ReviveMemberObs {
    codinghub_lifecycle::revive::ReviveMemberObs {
        member,
        g,
        core_seat_state: None,
        resume_runtime: None,
    }
}

#[test]
fn c1680_1a_revive_production_entry_fails_closed_on_uncertain_without_opt_in_switch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    // 1) Direct send_shell_command_clean with default options (NO require_no_live_agent switch)
    // must refuse when get_terminal fails with an error.
    let io = Arc::new(C1680TerminalIo::default());
    io.snaps.lock().unwrap().insert("t-sup".to_string(), Err("rpc timeout".to_string()));
    let reset_called = Arc::new(Mutex::new(false));
    let rc = reset_called.clone();
    let res = send_shell_command_clean(
        "t-sup",
        "codex resume sess-sup",
        io.as_ref(),
        &SendShellOptions {
            shell_pid: Some(12345),
            reset_pty: Some(Arc::new(move |_| *rc.lock().unwrap() = true)),
            ..Default::default()
        },
    );
    assert_ne!(res.status, 0, "default send_shell_command_clean must fail closed on get_terminal error");
    assert!(!*reset_called.lock().unwrap(), "must NOT reset PTY on get_terminal error");
    assert!(io.writes.lock().unwrap().is_empty(), "must NOT write launch cmd on error");

    // 2) Production heal_member with default HealContext: when get_terminal & list_terminals
    // error out (uncertain pane state), must neither stop_terminal, start_terminal, nor send.
    *io.list_err.lock().unwrap() = Some("hc rpc timeout".to_string());
    let mut ctx = codinghub_lifecycle::revive::HealContext::new(io.clone(), true);
    ctx.root = root.to_path_buf();
    ctx.env = Some(HashMap::from([("CODINGHUB_TEST".to_string(), "1".to_string())]));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    let member = RosterMember::new("supervisor", "supervisor", "codex", "t-sup", "sess-sup", "—", "—", "local", "在岗", "");
    let stale_g = codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".to_string()),
        fg_argv: vec!["bash".to_string()],
        ..Default::default()
    };
    let out = codinghub_lifecycle::revive::heal_member(&c1680_make_heal_obs(member, stale_g), &ctx).unwrap();
    assert!(!out.ok, "uncertain pane must NOT report healed: {out:?}");
    assert!(io.stops.lock().unwrap().is_empty(), "must NOT stop_terminal when uncertain: {:?}", io.stops.lock().unwrap());
    assert!(io.starts.lock().unwrap().is_empty(), "must NOT start_terminal when uncertain: {:?}", io.starts.lock().unwrap());
    assert!(io.writes.lock().unwrap().is_empty(), "must NOT write launch cmd when uncertain");

    // 3) Production heal_member when old pane is dead, new shell starts, but new shell never
    // becomes a confirmed idle shell (poll timeout / unreadable): must fail closed with zero reset/write.
    let io2 = Arc::new(C1680TerminalIo::default());
    io2.snaps.lock().unwrap().insert("t-sup".to_string(), Ok(None));
    let reset2 = Arc::new(Mutex::new(false));
    let r2 = reset2.clone();
    let mut ctx2 = codinghub_lifecycle::revive::HealContext::new(io2.clone(), true);
    ctx2.root = root.to_path_buf();
    ctx2.env = Some(HashMap::from([("CODINGHUB_TEST".to_string(), "1".to_string())]));
    ctx2.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx2.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx2.reset_pty = Some(Arc::new(move |_| *r2.lock().unwrap() = true));
    ctx2.sleep_ms = Some(Arc::new(|_| {}));
    let member2 = RosterMember::new("supervisor", "supervisor", "codex", "t-sup", "sess-sup", "—", "—", "local", "在岗", "");
    let dead_g = codinghub_lifecycle::watchdog::TerminalObservation { not_found: true, error: true, ..Default::default() };
    let out2 = codinghub_lifecycle::revive::heal_member(&c1680_make_heal_obs(member2, dead_g), &ctx2).unwrap();
    assert!(!out2.ok, "unconfirmed new shell must fail closed: {out2:?}");
    assert!(!*reset2.lock().unwrap(), "must NOT reset PTY when new shell poll timed out");
    assert!(io2.writes.lock().unwrap().is_empty(), "must NOT write launch cmd when new shell poll timed out");
}

#[test]
fn c1680_1b_revive_live_agent_on_own_pane_never_falls_through_to_stop_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let io = Arc::new(C1680TerminalIo::default());
    // Fresh snapshot shows a live claude agent already running in t-sup!
    io.snaps.lock().unwrap().insert(
        "t-sup".to_string(),
        Ok(Some(TerminalSnapshot {
            hc_term: "t-sup".to_string(),
            address: Some("t-sup".to_string()),
            live: true,
            state: Some("live".to_string()),
            status_app: Some("claude-code".to_string()),
            fg_argv: vec!["claude".to_string(), "--resume".to_string(), "sess-sup".to_string()],
            ..Default::default()
        })),
    );
    let reset_called = Arc::new(Mutex::new(false));
    let rc = reset_called.clone();
    let mut ctx = codinghub_lifecycle::revive::HealContext::new(io.clone(), true);
    ctx.root = root.to_path_buf();
    ctx.env = Some(HashMap::from([("CODINGHUB_TEST".to_string(), "1".to_string())]));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.reset_pty = Some(Arc::new(move |_| *rc.lock().unwrap() = true));
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    let member = RosterMember::new("supervisor", "supervisor", "claude", "t-sup", "sess-sup", "—", "—", "local", "在岗", "");
    let stale_g = codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".to_string()),
        fg_argv: vec!["bash".to_string()],
        ..Default::default()
    };
    let out = codinghub_lifecycle::revive::heal_member(&c1680_make_heal_obs(member, stale_g), &ctx).unwrap();
    assert!(!out.ok, "already-live seat must NOT claim revived: {out:?}");
    assert_eq!(out.reason, "already_live", "must classify live agent as already_live: {out:?}");
    assert!(io.stops.lock().unwrap().is_empty(), "MUST NEVER fall through to stop_terminal on a live agent!");
    assert!(io.starts.lock().unwrap().is_empty(), "MUST NEVER start duplicate terminal for a live agent!");
    assert!(!*reset_called.lock().unwrap(), "MUST NEVER reset PTY on a live agent!");
    assert!(io.writes.lock().unwrap().is_empty(), "MUST NEVER write launch cmd into a live agent!");
}

#[test]
fn c1680_2_cmd_complete_rejects_forged_labels_and_accepts_real_inplace_proc_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj");
    write_roster(&root);

    let fake_proc = dir.path().join("proc");
    let fake_cfg = dir.path().join("claude-cfg");
    let fake_pid = 42424i64;
    std::fs::create_dir_all(fake_proc.join(fake_pid.to_string())).unwrap();
    std::fs::create_dir_all(fake_cfg.join("sessions")).unwrap();
    // /proc/<pid>/environ carries CLAUDE_CONFIG_DIR (unforgeable OS proc env)
    std::fs::write(
        fake_proc.join(fake_pid.to_string()).join("environ"),
        format!("CLAUDE_CONFIG_DIR={}\0", fake_cfg.display()),
    )
    .unwrap();

    let lock_payload = json!({
        "pid": 1234,
        "role": "supervisor",
        "phase": "switching",
        "blocked": true,
        "reason": "first_sentence_undelivered:timeout",
        "oldNativeId": "sess-old-1",
        "newNativeId": "sess-new-42",
        "engine": "claude"
    });
    let _ = rotate_lock::write_rotate_lock(&root, "supervisor", &lock_payload);

    // Case A: OLD session forges BOTH terminal labels (`agent_panel.session_id` + `codinghub.native_id`)
    // to match `newNativeId`, while actual process argv + sessions/<pid>.json still show `sess-old-1`!
    std::fs::write(
        fake_cfg.join("sessions").join(format!("{fake_pid}.json")),
        json!({ "pid": fake_pid, "sessionId": "sess-old-1" }).to_string(),
    )
    .unwrap();
    let io = Arc::new(RecordingTerminalIo::default());
    let mut forged_labels = BTreeMap::new();
    forged_labels.insert("codinghub.lifecycle".to_string(), "rotating_blocked".to_string());
    forged_labels.insert("agent_panel.session_id".to_string(), "sess-new-42".to_string());
    forged_labels.insert("codinghub.native_id".to_string(), "sess-new-42".to_string());
    *io.snapshot.lock().unwrap() = Some(TerminalSnapshot {
        hc_term: "t-sup".to_string(),
        live: true,
        state: Some("live".to_string()),
        fg_pid: Some(fake_pid),
        pid: Some(fake_pid),
        labels: forged_labels,
        fg_argv: vec!["claude".to_string(), "--resume".to_string(), "sess-old-1".to_string()],
        ..Default::default()
    });
    let mut deps = RotateDeps::new(io.clone(), Arc::new(StubMailSender));
    deps.env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
    deps.proc_root = Some(fake_proc.clone());
    let member = RosterMember::new("supervisor", "supervisor", "claude", "t-sup", "sess-old-1", "—", "—", "local", "在岗", "");
    let noop_log: LogFn = Arc::new(|_: &str, _: &str| {});
    let self_caller = RotateCaller {
        role: "supervisor".to_string(),
        position: Some("supervisor".to_string()),
        in_hc: true,
        is_subcli: false,
        is_external: false,
    };

    let forged_err = cmd_complete(
        &CmdParams {
            root: root.clone(),
            member: member.clone(),
            caller: self_caller.clone(),
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(forged_err.is_err(), "forged terminal labels must NOT allow old session to unlock!");
    assert_eq!(forged_err.unwrap_err().code, 4);

    // Case B: REAL in-place /new session: terminal labels & fg_argv are STILL `sess-old-1`,
    // ONLY the unforgeable OS process session file `sessions/<pid>.json` has `sess-new-42`.
    std::fs::write(
        fake_cfg.join("sessions").join(format!("{fake_pid}.json")),
        json!({ "pid": fake_pid, "sessionId": "sess-new-42" }).to_string(),
    )
    .unwrap();
    {
        let mut snap = io.snapshot.lock().unwrap();
        let s = snap.as_mut().unwrap();
        s.labels.insert("agent_panel.session_id".to_string(), "sess-old-1".to_string());
        s.labels.remove("codinghub.native_id");
    }
    let inplace_ok = cmd_complete(
        &CmdParams {
            root: root.clone(),
            member: member.clone(),
            caller: self_caller.clone(),
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(inplace_ok.is_ok(), "real in-place /new session must self-complete via proc/store proof: {inplace_ok:?}");

    // Case C: No reliable proof -> self rejected (exit 4), human still allowed!
    let _ = rotate_lock::write_rotate_lock(&root, "supervisor", &lock_payload);
    let _ = std::fs::remove_file(fake_cfg.join("sessions").join(format!("{fake_pid}.json")));
    {
        let mut snap = io.snapshot.lock().unwrap();
        let s = snap.as_mut().unwrap();
        s.fg_argv = vec!["claude".to_string()];
        s.labels.insert("agent_panel.session_id".to_string(), "sess-new-42".to_string());
    }
    let no_proof_err = cmd_complete(
        &CmdParams {
            root: root.clone(),
            member: member.clone(),
            caller: self_caller,
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(no_proof_err.is_err(), "missing unforgeable proof must reject self");
    assert_eq!(no_proof_err.unwrap_err().code, 4);

    let human_ok = cmd_complete(
        &CmdParams {
            root,
            member,
            caller: RotateCaller {
                role: "human".to_string(),
                position: Some("human".to_string()),
                in_hc: false,
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            roster: Default::default(),
            worker_nonce: None,
        },
        &deps,
        &noop_log,
    );
    assert!(human_ok.is_ok(), "human must still be able to unlock: {human_ok:?}");
}

#[test]
fn c1680_3_measure_storage_prefers_live_session_over_stale_larger_roster() {
    let dir = tempfile::tempdir().unwrap();
    let acc_home = dir.path().join("acc");
    let proj_dir = acc_home.join(".claude").join("projects").join("p1");
    std::fs::create_dir_all(&proj_dir).unwrap();
    // Stale roster session is huge (20 KB); live rotated session is small (1 KB).
    std::fs::write(proj_dir.join("old-big.jsonl"), vec![b'x'; 20_480]).unwrap();
    std::fs::write(proj_dir.join("new-small.jsonl"), vec![b'y'; 1_024]).unwrap();

    let member = RosterMember::new("leader", "leader", "claude", "t-leader", "old-big", "—", "—", "local", "在岗", "");
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.account_home".to_string(), acc_home.to_string_lossy().into_owned());
    let g_live = codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".to_string()),
        fg_argv: vec!["claude".to_string(), "--resume".to_string(), "new-small".to_string()],
        labels: labels.clone(),
        ..Default::default()
    };
    let io: Arc<dyn TerminalIo> = Arc::new(RecordingTerminalIo::default());
    let mail: Arc<dyn MailSender> = Arc::new(StubMailSender);
    let m = codinghub_lifecycle::watchdog::measure_storage_default(&member, &g_live, dir.path(), &io, &mail)
        .expect("live storage measurement");
    assert_eq!(m.jsonl_bytes, Some(1024.0), "must use live session size (1024), NEVER max(live, stale roster=20480)");

    // Fallback: when live session file cannot be measured, fall back to roster session.
    let g_unmeasurable = codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".to_string()),
        fg_argv: vec!["claude".to_string(), "--resume".to_string(), "missing-live".to_string()],
        labels,
        ..Default::default()
    };
    let fb = codinghub_lifecycle::watchdog::measure_storage_default(&member, &g_unmeasurable, dir.path(), &io, &mail)
        .expect("fallback roster measurement");
    assert_eq!(fb.jsonl_bytes, Some(20_480.0), "must fall back to roster when live cannot be measured");
}

#[test]
fn c1680_4_staggered_heal_rechecks_fresh_state_and_skips_already_online_seat() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let roster = codinghub_project::roster::parse_roster(root).unwrap();

    let io = Arc::new(C1680TerminalIo::default());
    // Both leader and supervisor are initially offline.
    io.snaps.lock().unwrap().insert("t-leader".to_string(), Ok(None));
    io.snaps.lock().unwrap().insert("t-sup".to_string(), Ok(None));

    let healed_roles: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hr = healed_roles.clone();
    let io_for_heal = io.clone();

    let mut deps = codinghub_lifecycle::watchdog::WatchdogDeps::new(
        io.clone(),
        Arc::new(StubMailSender),
        Arc::new(StubSeatStateSource),
    );
    deps.hc_core_reachable = Some(Arc::new(|| true));
    deps.heal = Some(Arc::new(move |req| {
        hr.lock().unwrap().push(req.member.role.clone());
        // While leader is healing, supervisor comes back online independently!
        if req.member.role == "leader" {
            io_for_heal.snaps.lock().unwrap().insert(
                "t-sup".to_string(),
                Ok(Some(TerminalSnapshot {
                    hc_term: "t-sup".to_string(),
                    address: Some("t-sup".to_string()),
                    live: true,
                    state: Some("idle".to_string()),
                    status_app: Some("codex".to_string()),
                    fg_argv: vec!["codex".to_string(), "resume".to_string(), "sess-sup".to_string()],
                    ..Default::default()
                })),
            );
        }
        codinghub_lifecycle::watchdog::HealOutcome {
            ok: true,
            term: req.member.hc_term.clone(),
            ..Default::default()
        }
    }));

    let mut ctx = codinghub_lifecycle::watchdog::WatchdogTickContext {
        root: root.to_path_buf(),
        roster,
        is_s_mode: false,
        now_ms: 1_700_000_000_000,
        env: HashMap::from([
            ("CODINGHUB_TEST".to_string(), "1".to_string()),
            ("WATCHDOG_NO_SEND".to_string(), "1".to_string()),
            ("WATCHDOG_REVIVE_STAGGER_MS".to_string(), "5".to_string()),
        ]),
        proc_root: dir.path().join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: None,
        health_probe_log_path: None,
        health_probe_port: None,
    };
    let _out = codinghub_lifecycle::watchdog::watchdog_tick(&mut ctx, &deps);
    assert_eq!(
        *healed_roles.lock().unwrap(),
        vec!["leader".to_string()],
        "supervisor came online during leader heal/stagger and MUST be skipped without duplicate revive"
    );
}

#[test]
fn c1680_6_watchdog_preparing_timeout_never_hard_fallbacks_leader() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let roster = codinghub_project::roster::parse_roster(root).unwrap();

    // Leader is in rotating + phase=preparing + mode=force, already past prepare_timeout_min!
    let _ = rotate_lock::write_rotate_lock(
        root,
        "leader",
        &json!({
            "pid": 9999,
            "role": "leader",
            "phase": "preparing",
            "mode": "force",
            "phaseStartedAt": 1_700_000_000_000_i64,
            "startedAt": 1_700_000_000_000_i64
        }),
    );

    let io = Arc::new(C1680TerminalIo::default());
    let mut leader_labels = BTreeMap::new();
    leader_labels.insert("codinghub.lifecycle".to_string(), "rotating".to_string());
    io.snaps.lock().unwrap().insert(
        "t-leader".to_string(),
        Ok(Some(TerminalSnapshot {
            hc_term: "t-leader".to_string(),
            address: Some("t-leader".to_string()),
            live: true,
            state: Some("idle".to_string()),
            labels: leader_labels,
            fg_argv: vec!["claude".to_string(), "--resume".to_string(), "sess-leader".to_string()],
            ..Default::default()
        })),
    );
    io.snaps.lock().unwrap().insert(
        "t-sup".to_string(),
        Ok(Some(TerminalSnapshot {
            hc_term: "t-sup".to_string(),
            address: Some("t-sup".to_string()),
            live: true,
            state: Some("idle".to_string()),
            fg_argv: vec!["codex".to_string(), "resume".to_string(), "sess-sup".to_string()],
            ..Default::default()
        })),
    );

    let hard_fallback_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hfc = hard_fallback_calls.clone();
    let sent_alerts: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let sa = sent_alerts.clone();

    let mut deps = codinghub_lifecycle::watchdog::WatchdogDeps::new(
        io,
        Arc::new(StubMailSender),
        Arc::new(StubSeatStateSource),
    );
    deps.hc_core_reachable = Some(Arc::new(|| true));
    deps.spawn_rotate_hard_fallback = Some(Arc::new(move |role, _root| {
        hfc.lock().unwrap().push(role.to_string());
        Some(12345)
    }));
    deps.send_typed_fn = Some(Arc::new(move |to, args| {
        sa.lock().unwrap().push((to.to_string(), args.to_vec()));
        Some("m-alert".to_string())
    }));

    let mut ctx = codinghub_lifecycle::watchdog::WatchdogTickContext {
        root: root.to_path_buf(),
        roster,
        is_s_mode: false,
        // 10 minutes after phaseStartedAt (exceeds default 3min prepare_timeout_min)
        now_ms: 1_700_000_600_000,
        env: HashMap::from([("CODINGHUB_TEST".to_string(), "1".to_string())]),
        proc_root: dir.path().join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: None,
        health_probe_log_path: None,
        health_probe_port: None,
    };
    let _out = codinghub_lifecycle::watchdog::watchdog_tick(&mut ctx, &deps);
    assert!(
        hard_fallback_calls.lock().unwrap().is_empty(),
        "watchdog MUST NEVER spawn rotate --exec --hard-fallback for leader: {:?}",
        hard_fallback_calls.lock().unwrap()
    );
    assert!(
        !sent_alerts.lock().unwrap().is_empty(),
        "watchdog must send reminder instead of hard-fallback for leader"
    );
}

struct C1685SeqTerminalIo {
    corpse_list: Mutex<Result<Vec<TerminalSnapshot>, String>>,
    list_seq: Mutex<std::collections::VecDeque<Result<Vec<TerminalSnapshot>, String>>>,
    get_seq: Mutex<std::collections::VecDeque<Result<Option<TerminalSnapshot>, String>>>,
    fallback: Mutex<Result<Option<TerminalSnapshot>, String>>,
    on_write: Mutex<Option<Box<dyn Fn(&C1685SeqTerminalIo) + Send + Sync>>>,
    writes: Mutex<Vec<(String, String)>>,
    stops: Mutex<Vec<String>>,
    starts: Mutex<Vec<String>>,
}

impl C1685SeqTerminalIo {
    fn new(
        corpse_list: Vec<TerminalSnapshot>,
        seq: Vec<Result<Option<TerminalSnapshot>, String>>,
        fallback: Result<Option<TerminalSnapshot>, String>,
    ) -> Self {
        Self {
            corpse_list: Mutex::new(Ok(corpse_list)),
            list_seq: Mutex::new(std::collections::VecDeque::new()),
            get_seq: Mutex::new(seq.into()),
            fallback: Mutex::new(fallback),
            on_write: Mutex::new(None),
            writes: Mutex::new(Vec::new()),
            stops: Mutex::new(Vec::new()),
            starts: Mutex::new(Vec::new()),
        }
    }
}

impl TerminalIo for C1685SeqTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        let next = self.list_seq.lock().unwrap().pop_front()
            .unwrap_or_else(|| self.corpse_list.lock().unwrap().clone());
        next.map_err(CoreRpcError::internal)
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let next = self.get_seq.lock().unwrap().pop_front()
            .unwrap_or_else(|| self.fallback.lock().unwrap().clone());
        next.map_err(CoreRpcError::internal)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes.lock().unwrap().push((term.to_string(), text.to_string()));
        if let Some(cb) = self.on_write.lock().unwrap().take() {
            cb(self);
        }
        Ok(())
    }
    fn send_keys(&self, _term: &str, _keys: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        self.starts.lock().unwrap().push(req.role.clone());
        Ok(TerminalStartOutcome { exit_code: 0, ..Default::default() })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.stops.lock().unwrap().push(term.to_string());
        Ok(())
    }
    fn set_label(&self, _term: &str, _key: &str, _value: &str) -> Result<(), CoreRpcError> { Ok(()) }
}

fn c1685_idle_snap(root: &Path) -> TerminalSnapshot {
    let mut labels = BTreeMap::new();
    labels.insert("codinghub.role".to_string(), "supervisor".to_string());
    TerminalSnapshot {
        hc_term: "t-sup".to_string(),
        name: Some("t-sup".to_string()),
        address: Some("addr-sup".to_string()),
        live: true,
        state: None,
        cwd: Some(root.to_path_buf()),
        fg_argv: vec!["bash".to_string()],
        labels,
        ..Default::default()
    }
}

fn c1685_live_snap(root: &Path) -> TerminalSnapshot {
    TerminalSnapshot {
        status_app: Some("codex".to_string()),
        state: Some("working".to_string()),
        fg_argv: vec!["codex".to_string(), "resume".to_string(), "sess-sup".to_string()],
        ..c1685_idle_snap(root)
    }
}

fn c1685_run_heal(root: &Path, io: Arc<C1685SeqTerminalIo>) -> codinghub_lifecycle::revive::HealOutcome {
    let mut ctx = codinghub_lifecycle::revive::HealContext::new(io, true);
    ctx.root = root.to_path_buf();
    ctx.env = Some(HashMap::from([("CODINGHUB_TEST".to_string(), "1".to_string())]));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    let mut member = RosterMember::new("supervisor", "supervisor", "codex", "t-sup", "sess-sup", "—", "—", "local", "在岗", "");
    member.home = Some(root.to_string_lossy().into_owned());
    let stale_g = codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".to_string()),
        fg_argv: vec!["bash".to_string()],
        ..Default::default()
    };
    codinghub_lifecycle::revive::heal_member(&c1680_make_heal_obs(member, stale_g), &ctx).unwrap()
}

#[test]
fn c1685_1_corpse_reuse_gap_live_agent_never_calls_stop_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let idle = c1685_idle_snap(root);
    let live = c1685_live_snap(root);
    // #1 entry probe -> idle, #2 select_owned_corpse -> idle, #3 g3 -> idle, #4 send guard -> live, #5 post-fail probe -> live
    let io = Arc::new(C1685SeqTerminalIo::new(
        vec![idle.clone()],
        vec![Ok(Some(idle.clone())), Ok(Some(idle.clone())), Ok(Some(idle)), Ok(Some(live.clone()))],
        Ok(Some(live)),
    ));
    let out = c1685_run_heal(root, io.clone());
    assert_eq!((out.ok, out.reason.as_str()), (false, "already_live"), "{out:?}");
    assert!(io.stops.lock().unwrap().is_empty(), "must NOT stop live pane: {:?}", io.stops.lock().unwrap());
    assert!(io.writes.lock().unwrap().is_empty(), "must NOT write into live pane");
    assert!(io.starts.lock().unwrap().is_empty(), "must NOT start duplicate terminal");
}

#[test]
fn c1685_2_corpse_reuse_gap_get_terminal_error_never_calls_stop_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let idle = c1685_idle_snap(root);
    // Pure production TerminalIo path (no HealContext override hooks):
    // #1 list_terminals returns idle corpse; subsequent list_terminals & get_terminal error out.
    let io = Arc::new(C1685SeqTerminalIo::new(
        vec![],
        vec![Ok(Some(idle.clone())), Ok(Some(idle.clone())), Ok(Some(idle.clone())), Err("hc rpc timeout".into())],
        Err("hc rpc timeout".into()),
    ));
    io.list_seq.lock().unwrap().push_back(Ok(vec![idle]));
    *io.corpse_list.lock().unwrap() = Err("hc ls timeout".into());
    let out = c1685_run_heal(root, io.clone());
    assert_eq!((out.ok, out.reason.as_str()), (false, "uncertain_pane"), "{out:?}");
    assert!(io.stops.lock().unwrap().is_empty(), "must NOT stop uncertain pane: {:?}", io.stops.lock().unwrap());
    assert!(io.writes.lock().unwrap().is_empty(), "must NOT write into uncertain pane");
    assert!(io.starts.lock().unwrap().is_empty(), "must NOT start duplicate terminal on uncertain pane");
}

#[test]
fn c1685_3_corpse_reuse_verify_transient_error_never_calls_stop_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let idle = c1685_idle_snap(root);
    let live = c1685_live_snap(root);
    let io = Arc::new(C1685SeqTerminalIo::new(vec![idle.clone()], vec![], Ok(Some(idle))));
    let live_after = live.clone();
    *io.on_write.lock().unwrap() = Some(Box::new(move |tio| {
        // Right after resume command is written: verify_engine_startup hits 1 transient error,
        // then subsequent probe sees the live agent running.
        tio.get_seq.lock().unwrap().push_back(Err("transient hc error".into()));
        tio.list_seq.lock().unwrap().push_back(Err("transient hc ls error".into()));
        *tio.fallback.lock().unwrap() = Ok(Some(live_after.clone()));
        *tio.corpse_list.lock().unwrap() = Ok(vec![live_after.clone()]);
    }));
    let out = c1685_run_heal(root, io.clone());
    assert_eq!((out.ok, out.reason.as_str()), (false, "already_live"), "{out:?}");
    assert_eq!(io.writes.lock().unwrap().len(), 1, "resume cmd was written once");
    assert!(io.stops.lock().unwrap().is_empty(), "must NOT kill pane after transient verify error: {:?}", io.stops.lock().unwrap());
    assert!(io.starts.lock().unwrap().is_empty(), "must NOT start duplicate terminal");
}

#[test]
fn c1685_4_probe_fresh_own_pane_and_name_match_hold_with_get_terminal_hook() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let live = c1685_live_snap(root);
    let io = Arc::new(C1685SeqTerminalIo::new(vec![live.clone()], vec![Ok(Some(live.clone()))], Ok(Some(live))));
    let mut ctx = codinghub_lifecycle::revive::HealContext::new(io.clone(), true);
    ctx.root = root.to_path_buf();
    ctx.env = Some(HashMap::from([("CODINGHUB_TEST".to_string(), "1".to_string())]));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    // Even with get_terminal override set, probe_fresh_own_pane must NOT blindly return Dead!
    ctx.get_terminal = Some(Arc::new(|_| None));
    let mut member = RosterMember::new("supervisor", "supervisor", "codex", "t-sup", "sess-sup", "—", "—", "local", "在岗", "");
    member.home = Some(root.to_string_lossy().into_owned());
    let stale_g = codinghub_lifecycle::watchdog::TerminalObservation { state: Some("live".into()), fg_argv: vec!["bash".into()], ..Default::default() };
    let out = codinghub_lifecycle::revive::heal_member(&c1680_make_heal_obs(member, stale_g), &ctx).unwrap();
    assert_eq!((out.ok, out.reason.as_str()), (false, "already_live"), "{out:?}");
    assert!(io.stops.lock().unwrap().is_empty(), "must NOT stop live pane even when get_terminal hook is set");

    // Own-corpse check matches corpse_name ("t-sup") == obs.hc_term() even when corpse_addr ("addr-sup") differs.
    let idle = c1685_idle_snap(root);
    let live2 = c1685_live_snap(root);
    let io2 = Arc::new(C1685SeqTerminalIo::new(
        vec![idle.clone()],
        vec![Ok(Some(idle.clone())), Ok(Some(idle)), Ok(Some(live2.clone()))],
        Ok(Some(live2)),
    ));
    let out2 = c1685_run_heal(root, io2.clone());
    assert_eq!((out2.ok, out2.reason.as_str()), (false, "already_live"), "{out2:?}");
    assert!(io2.stops.lock().unwrap().is_empty() && io2.writes.lock().unwrap().is_empty());
}

#[test]
fn c1685_5_corpse_reuse_confirmed_idle_shell_after_fail_allows_stop_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_roster(root);
    let idle = c1685_idle_snap(root);
    let io = Arc::new(C1685SeqTerminalIo::new(vec![idle.clone()], vec![], Ok(Some(idle))));
    let mut ctx = codinghub_lifecycle::revive::HealContext::new(io.clone(), true);
    ctx.root = root.to_path_buf();
    ctx.env = Some(HashMap::from([
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("REVIVE_STARTUP_POLLS".to_string(), "1".to_string()),
        ("REVIVE_STARTUP_POLL_MS".to_string(), "0".to_string()),
    ]));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    let mut member = RosterMember::new("supervisor", "supervisor", "codex", "t-sup", "sess-sup", "—", "—", "local", "在岗", "");
    member.home = Some(root.to_string_lossy().into_owned());
    let stale_g = codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".to_string()),
        fg_argv: vec!["bash".to_string()],
        ..Default::default()
    };
    let _out = codinghub_lifecycle::revive::heal_member(&c1680_make_heal_obs(member, stale_g), &ctx).unwrap();
    assert!(
        io.stops.lock().unwrap().iter().any(|s| s == "addr-sup"),
        "confirmed IdleShell after corpse reuse failure MUST be allowed to stop_terminal: {:?}",
        io.stops.lock().unwrap()
    );
}

#[test]
fn t855r3_rotate_active_resolves_live_address_when_roster_hcterm_drifted() {
    use codinghub_lifecycle::{LifecycleService, SeatStateSource};
    use codinghub_rpc_types::{RotateActionParams, VerifiedCaller};
    use serde_json::Value;
    use std::fs;

    struct NoopSeats;
    impl SeatStateSource for NoopSeats {
        fn list_seat_states(&self, _project_root: &Path) -> Result<Vec<Value>, CoreRpcError> {
            Ok(Vec::new())
        }
        fn get_seat_state(&self, _project_root: &Path, _role: &str) -> Result<Option<Value>, CoreRpcError> {
            Ok(None)
        }
    }

    let td = tempfile::tempdir().unwrap();
    let proj_a = td.path().join("proj-a");
    let proj_b = td.path().join("proj-b");
    for (proj, term) in [(&proj_a, "t-old-drifted"), (&proj_b, "t-lead-b")] {
        fs::create_dir_all(proj.join("ledger")).unwrap();
        fs::write(
            proj.join("ledger/roster.md"),
            format!(
                "# roster\n\n## 模式\n\nmode: M\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | {term} | sess-old | {} | — | 🟢 | drifted |\n",
                proj.display()
            ),
        ).unwrap();
    }
    let lock_dir_a = proj_a.join("work/handoffs/leader");
    fs::create_dir_all(&lock_dir_a).unwrap();
    fs::write(
        lock_dir_a.join(".rotate.lock"),
        r#"{"pid":999999,"role":"leader","phase":"switching","blocked":true,"engine":"claude"}"#,
    ).unwrap();

    let snap_a = TerminalSnapshot {
        hc_term: "proj-a-lead-new".into(),
        address: Some("t-lead-a-real".into()),
        name: Some("proj-a-lead-new".into()),
        cwd: Some(proj_a.clone()),
        live: true,
        state: Some("idle".into()),
        labels: BTreeMap::from([
            ("codinghub.role".into(), "leader".into()),
            ("codinghub.dir".into(), proj_a.to_string_lossy().into_owned()),
            ("codinghub.project".into(), "proj-a".into()),
        ]),
        ..Default::default()
    };
    let snap_b = TerminalSnapshot {
        hc_term: "proj-b-lead".into(),
        address: Some("t-lead-b-real".into()),
        name: Some("proj-b-lead".into()),
        cwd: Some(proj_b.clone()),
        live: true,
        state: Some("idle".into()),
        labels: BTreeMap::from([
            ("codinghub.role".into(), "leader".into()),
            ("codinghub.dir".into(), proj_b.to_string_lossy().into_owned()),
            ("codinghub.project".into(), "proj-b".into()),
        ]),
        ..Default::default()
    };
    let io = Arc::new(C1685SeqTerminalIo::new(vec![snap_a, snap_b], vec![], Ok(None)));
    let svc = LifecycleService::new(
        proj_a.clone(),
        td.path().join("registry.json"),
        io,
        Arc::new(StubMailSender::default()),
        Arc::new(NoopSeats),
    );
    let caller = VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: proj_a.clone(),
        project_root: Some(proj_a.clone()),
        is_external: false,
        source: "test".into(),
        pid: Some(std::process::id()),
        lang: None,
    };
    let res = svc.rotate_active(Some(&caller), &RotateActionParams::default()).unwrap();
    let item = res
        .active
        .iter()
        .find(|i| i.role.as_ref().and_then(|o| o.as_deref()) == Some("leader"))
        .expect("leader active item");
    assert_eq!(
        item.address.as_ref().and_then(|o| o.as_deref()),
        Some("t-lead-a-real"),
        "drifted roster hcTerm must fall back to live terminal address for proj-a leader: {item:?}"
    );
}

#[test]
fn c1699_resolve_live_address_rejects_cross_project_unlabeled_dead_and_ambiguous_panes() {
    use codinghub_lifecycle::LifecycleService;
    use codinghub_rpc_types::lifecycle::RotateActionParams;
    use codinghub_rpc_types::VerifiedCaller;
    use std::fs;

    let td = tempfile::tempdir().unwrap();
    let proj_a = td.path().join("a/app");
    let proj_b = td.path().join("b/app");
    for p in [&proj_a, &proj_b] {
        fs::create_dir_all(p.join("ledger")).unwrap();
        fs::write(
            p.join("ledger/roster.md"),
            "mode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| leader | leader | claude | old-drifted | nid-1 | local | 在线 | — |\n",
        ).unwrap();
    }
    let lock_dir_a = proj_a.join("work/handoffs/leader");
    fs::create_dir_all(&lock_dir_a).unwrap();
    fs::write(
        lock_dir_a.join(".rotate.lock"),
        r#"{"pid":999999,"role":"leader","phase":"switching","blocked":true,"engine":"claude"}"#,
    ).unwrap();

    struct NoopSeats;
    impl codinghub_lifecycle::traits::SeatStateSource for NoopSeats {
        fn list_seat_states(&self, _: &Path) -> Result<Vec<serde_json::Value>, CoreRpcError> { Ok(vec![]) }
        fn get_seat_state(&self, _: &Path, _: &str) -> Result<Option<serde_json::Value>, CoreRpcError> { Ok(None) }
    }
    let run_with = |snaps: Vec<TerminalSnapshot>| -> Option<String> {
        let io = Arc::new(C1685SeqTerminalIo::new(snaps, vec![], Ok(None)));
        let svc = LifecycleService::new(
            proj_a.clone(),
            td.path().join("registry.json"),
            io,
            Arc::new(StubMailSender::default()),
            Arc::new(NoopSeats),
        );
        let caller = VerifiedCaller {
            seat: None, position: None, is_host_human: true, is_subcli: false,
            subcli_job: None, subcli_name: None, hc_term: None,
            cwd: proj_a.clone(), project_root: Some(proj_a.clone()),
            is_external: false, source: "test".into(), pid: Some(std::process::id()), lang: None,
        };
        let res = svc.rotate_active(Some(&caller), &RotateActionParams::default()).unwrap();
        res.active
            .into_iter()
            .find(|i| i.role.as_ref().and_then(|o| o.as_deref()) == Some("leader"))
            .and_then(|i| i.address.flatten())
    };

    // 1. Two same-named projects (a/app vs b/app) + unlabeled terminal in b/app: MUST NOT bind b/app to a/app.
    let snap_b_same_name = TerminalSnapshot {
        hc_term: "b-lead-1".into(), address: Some("t-b-same-name".into()), live: true, state: Some("live".into()),
        cwd: Some(proj_b.clone()),
        labels: BTreeMap::from([("codinghub.role".into(), "leader".into()), ("codinghub.project".into(), "app".into())]),
        ..Default::default()
    };
    let snap_b_unlabeled = TerminalSnapshot {
        hc_term: "b-lead-2".into(), address: Some("t-b-unlabeled".into()), live: true, state: Some("live".into()),
        cwd: Some(proj_b.clone()),
        labels: BTreeMap::from([("codinghub.role".into(), "leader".into())]),
        ..Default::default()
    };
    assert_eq!(run_with(vec![snap_b_same_name, snap_b_unlabeled]), None, "must never bind another project's same-name or unlabeled terminal");

    // 2. Dead shell before live terminal in proj_a: MUST skip dead shell and pick live terminal.
    let snap_a_dead = TerminalSnapshot {
        hc_term: "a-dead".into(), address: Some("t-a-dead".into()), live: false, state: Some("exited".into()),
        cwd: Some(proj_a.clone()),
        labels: BTreeMap::from([("codinghub.role".into(), "leader".into()), ("codinghub.dir".into(), proj_a.to_string_lossy().into_owned())]),
        ..Default::default()
    };
    let snap_a_live = TerminalSnapshot {
        hc_term: "a-live".into(), address: Some("t-a-live".into()), live: true, state: Some("live".into()),
        cwd: Some(proj_a.clone()),
        labels: BTreeMap::from([("codinghub.role".into(), "leader".into())]),
        ..Default::default()
    };
    assert_eq!(run_with(vec![snap_a_dead, snap_a_live.clone()]), Some("t-a-live".into()), "must skip dead shell and pick live terminal in proj_a cwd");

    // 3. Multiple live terminals in proj_a: pick sole rotating* one; if none rotating, return None.
    let snap_a_live2 = TerminalSnapshot {
        hc_term: "a-live-2".into(), address: Some("t-a-live-2".into()), live: true, state: Some("live".into()),
        cwd: Some(proj_a.clone()),
        labels: BTreeMap::from([("codinghub.role".into(), "leader".into())]),
        ..Default::default()
    };
    assert_eq!(run_with(vec![snap_a_live.clone(), snap_a_live2.clone()]), None, "multiple live non-rotating candidates must return None");

    let mut snap_a_rotating = snap_a_live2;
    snap_a_rotating.labels.insert("codinghub.lifecycle".into(), "rotating_blocked".into());
    assert_eq!(run_with(vec![snap_a_live, snap_a_rotating]), Some("t-a-live-2".into()), "sole rotating candidate among multiple live terminals must win");
}

#[test]
fn c1712_cmd_cancel_drifted_term_positive_and_negative_cases() {
    use codinghub_lifecycle::rotate::prepare::cmd_cancel;
    use codinghub_lifecycle::rotate::HcResult;

    struct CancelIo {
        snaps: Vec<TerminalSnapshot>,
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl TerminalIo for CancelIo {
        fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
            Ok(self.snaps.clone())
        }
        fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
            Ok(self.snaps.iter().find(|s| s.hc_term == term || s.address.as_deref() == Some(term)).cloned())
        }
        fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
        fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn send_keys(&self, _term: &str, _keys: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn start_terminal(&self, _req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { Ok(TerminalStartOutcome::default()) }
        fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
            self.calls.lock().unwrap().push(vec!["label".into(), term.into(), format!("{key}={value}")]);
            Ok(())
        }
    }
    let noop_log: LogFn = Arc::new(|_, _| {});
    let write_lock = |root: &Path, role: &str, body: serde_json::Value| {
        let p = root.join("work/handoffs").join(role).join(".rotate.lock");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body.to_string()).unwrap();
        p
    };
    let mk_params = |root: &Path, caller_role: &str, caller_in_hc: bool, target_term: &str, target_role: &str| {
        let roster = codinghub_project::roster::ParsedRoster {
            mode: Some("M".to_string()),
            full_access: true,
            verifier_mode: "leader".into(),
            members: vec![
                RosterMember {
                    name: "leader".into(), role: "leader".into(), position: "leader".into(),
                    engine: Some("claude".into()), hc_term: Some((if target_role == "leader" { target_term } else { "t-lead" }).to_string()), ..Default::default()
                },
                RosterMember {
                    name: "supervisor".into(), role: "supervisor".into(), position: "supervisor".into(),
                    engine: Some("agy".into()), hc_term: Some((if target_role == "supervisor" { target_term } else { "t-sup" }).to_string()), ..Default::default()
                },
            ],
            ..Default::default()
        };
        let member = roster.members.iter().find(|m| m.role == target_role).unwrap().clone();
        CmdParams {
            root: root.to_path_buf(),
            member,
            roster,
            caller: RotateCaller {
                role: caller_role.into(),
                in_hc: caller_in_hc,
                position: if caller_role == "human" { None } else { Some(caller_role.into()) },
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            worker_nonce: None,
        }
    };

    // 1) Positive A: roster term drifted (absent) + blocked lock + unique live pane (`live: true, state: "idle"`)
    let tmp = tempfile::tempdir().unwrap();
    let lock_p = write_lock(tmp.path(), "leader", json!({"pid": 999999, "role": "leader", "phase": "switching", "blocked": true, "engine": "claude"}));
    let calls_a = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let io_a = Arc::new(CancelIo {
        snaps: vec![TerminalSnapshot {
            hc_term: "new-lead".into(), address: Some("t-new-lead".into()), live: true, state: Some("idle".into()),
            cwd: Some(tmp.path().to_path_buf()),
            labels: BTreeMap::from([("codinghub.role".into(), "leader".into()), ("codinghub.dir".into(), tmp.path().to_string_lossy().into_owned()), ("codinghub.lifecycle".into(), "rotating_blocked".into())]),
            ..Default::default()
        }],
        calls: Arc::clone(&calls_a),
    });
    let mut deps_a = RotateDeps::new(io_a, Arc::new(StubMailSender));
    let ca_clone = Arc::clone(&calls_a);
    deps_a.hc = Some(Arc::new(move |args: &[String], _t: i64| {
        ca_clone.lock().unwrap().push(args.to_vec());
        HcResult { status: 0, out: String::new(), err: String::new(), error: None }
    }));
    let res_a = cmd_cancel(&mk_params(tmp.path(), "human", false, "t-old-drifted", "leader"), &deps_a, &noop_log).expect("drifted cancel must succeed for human");
    assert!(!lock_p.exists(), "lock must be cleared");
    assert!(res_a.stdout.as_deref().unwrap_or("").contains("t-new-lead"), "{:?}", res_a.stdout);
    let log_a = calls_a.lock().unwrap();
    assert!(log_a.iter().all(|c| !c.iter().any(|a| a == "t-old-drifted")), "must never touch old drifted term: {log_a:?}");
    assert!(log_a.iter().any(|c| c.first().map(String::as_str) == Some("label") && c.get(1).map(String::as_str) == Some("t-new-lead")), "must clear label on unique live pane: {log_a:?}");

    // 2) Negative B: no lock and no label -> exit 5
    let err_b = cmd_cancel(&mk_params(tmp.path(), "human", false, "t-old-drifted", "leader"), &deps_a, &noop_log).unwrap_err();
    assert_eq!(err_b.code, 5, "{err_b:?}");

    // 3) Negative C: old term name occupied by another seat (`other`) OR unlabeled foreign cwd -> untouched!
    let tmp_c = tempfile::tempdir().unwrap();
    let lock_c = write_lock(tmp_c.path(), "leader", json!({"pid": 999999, "role": "leader", "phase": "switching", "blocked": true, "engine": "claude"}));
    let calls_c = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let io_c = Arc::new(CancelIo {
        snaps: vec![TerminalSnapshot {
            hc_term: "t-reused".into(), address: Some("t-reused".into()), live: true, state: Some("idle".into()),
            cwd: Some(tmp_c.path().to_path_buf()),
            labels: BTreeMap::from([("codinghub.role".into(), "other".into()), ("codinghub.dir".into(), tmp_c.path().to_string_lossy().into_owned()), ("codinghub.lifecycle".into(), "rotating_blocked".into())]),
            ..Default::default()
        }],
        calls: Arc::clone(&calls_c),
    });
    let mut deps_c = RotateDeps::new(io_c, Arc::new(StubMailSender));
    let cc_clone = Arc::clone(&calls_c);
    deps_c.hc = Some(Arc::new(move |args: &[String], _t: i64| {
        cc_clone.lock().unwrap().push(args.to_vec());
        HcResult { status: 0, out: String::new(), err: String::new(), error: None }
    }));
    let res_c = cmd_cancel(&mk_params(tmp_c.path(), "human", false, "t-reused", "leader"), &deps_c, &noop_log).expect("reused old term cancel must succeed by clearing lock only");
    assert!(!lock_c.exists());
    assert!(calls_c.lock().unwrap().is_empty(), "must never touch seat occupying old term name: {:?}", calls_c.lock().unwrap());
    assert!(res_c.stdout.as_deref().unwrap_or("").contains("仅清锁未操作任何终端"), "{:?}", res_c.stdout);

    // 3b) Negative C2: old term name occupied by unlabeled live pane (`live: true, state: "idle"`, no codinghub.role/lifecycle) -> untouched!
    let lock_c2 = write_lock(tmp_c.path(), "leader", json!({"pid": 999999, "role": "leader", "phase": "switching", "blocked": true, "engine": "claude"}));
    let calls_c2 = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let io_c2 = Arc::new(CancelIo {
        snaps: vec![TerminalSnapshot {
            hc_term: "t-unlabeled".into(), address: Some("t-unlabeled".into()), live: true, state: Some("idle".into()),
            cwd: Some(tmp_c.path().to_path_buf()),
            labels: BTreeMap::new(),
            ..Default::default()
        }],
        calls: Arc::clone(&calls_c2),
    });
    let mut deps_c2 = RotateDeps::new(io_c2, Arc::new(StubMailSender));
    let cc2 = Arc::clone(&calls_c2);
    deps_c2.hc = Some(Arc::new(move |args: &[String], _t: i64| {
        cc2.lock().unwrap().push(args.to_vec());
        HcResult { status: 0, out: String::new(), err: String::new(), error: None }
    }));
    let res_c2 = cmd_cancel(&mk_params(tmp_c.path(), "human", false, "t-unlabeled", "leader"), &deps_c2, &noop_log).expect("unlabeled pane must be treated as drifted");
    assert!(!lock_c2.exists());
    assert!(calls_c2.lock().unwrap().is_empty(), "must never touch unlabeled occupant: {:?}", calls_c2.lock().unwrap());
    assert!(res_c2.stdout.as_deref().unwrap_or("").contains("仅清锁未操作任何终端"), "{:?}", res_c2.stdout);

    // 4) Negative D/E/F: non-human seat cancel rejected (code 4); leader cannot cancel healthy `rotating` lock
    let tmp_d = tempfile::tempdir().unwrap();
    let _lock_d = write_lock(tmp_d.path(), "leader", json!({"pid": 999999, "role": "leader", "phase": "switching", "blocked": true, "engine": "claude"}));
    let err_d = cmd_cancel(&mk_params(tmp_d.path(), "supervisor", true, "t-old-drifted", "leader"), &deps_c, &noop_log).unwrap_err();
    assert_eq!(err_d.code, 4, "{err_d:?}");
    let err_e = cmd_cancel(&mk_params(tmp_d.path(), "unknown", true, "t-old-drifted", "leader"), &deps_c, &noop_log).unwrap_err();
    assert_eq!(err_e.code, 4, "{err_e:?}");
    let _lock_f = write_lock(tmp_d.path(), "supervisor", json!({"pid": std::process::id(), "role": "supervisor", "phase": "switching", "blocked": false, "engine": "agy", "startedAt": deps_c.now_ms()}));
    let err_f = cmd_cancel(&mk_params(tmp_d.path(), "leader", true, "t-old-sup", "supervisor"), &deps_c, &noop_log).unwrap_err();
    assert_eq!(err_f.code, 4, "leader must not cancel healthy rotating lock: {err_f:?}");
}

