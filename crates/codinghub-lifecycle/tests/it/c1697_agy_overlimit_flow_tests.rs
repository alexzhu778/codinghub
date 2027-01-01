//! C1697 end-to-end production-entry test for `agy` seat over-110% storage:
//! account_home != project_root -> measure_storage_default -> busy enters
//! collect_over_thresholds -> immediate rotate_require while busy ->
//! normal mail to supervisor is paused while hold is active.

use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    OverlimitCheckParams, TerminalObservation, collect_over_thresholds, measure_storage_default,
    run_watchdog_overlimit_check,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_mail::mail::release_rotate_overlimit_hold;
use codinghub_project::roster::RosterMember;
use codinghub_project::rotate_overlimit::{
    is_rotate_passable_letter_fields, is_seat_hold_active_for_rotate, read_rotate_overlimit_state,
};
use codinghub_rpc_types::CoreRpcError;
use codinghub_rpc_types::lifecycle::RotateSettings;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::Path;
use std::sync::{Arc, Mutex};

struct NoopTerminalIo;
impl TerminalIo for NoopTerminalIo {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(vec![]) }
    fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(None) }
    fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
    fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn send_keys(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome::default())
    }
    fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn set_label(&self, _: &str, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
}

struct NoopMailSender;
impl MailSender for NoopMailSender {
    fn send_mail(&self, _: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult { mail_id: "m-1".into() })
    }
    fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
}

#[test]
fn c1697_agy_distinct_account_home_over_110pct_busy_immediate_require_and_mail_hold() {
    let td = tempfile::tempdir().unwrap();
    let proj_root = td.path().join("project-workspace");
    let account_home = td.path().join("agy-account-home");
    fs::create_dir_all(proj_root.join("ledger")).unwrap();
    fs::write(
        proj_root.join("ledger/roster.md"),
        "mode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t-lead | nid-lead | — | local | 在岗 | |\n| supervisor | supervisor | agy | t-sup | sess-agy-1 | — | local | 在岗 | |\n",
    )
    .unwrap();

    // Seed sparse 80 MB agy conversation DB under account_home (NOT proj_root), > 110% of 70 MB default.
    let conv_dir = account_home.join(".gemini/antigravity-cli/conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    let db_bytes: u64 = 80 * 1024 * 1024;
    File::create(conv_dir.join("sess-agy-1.db")).unwrap().set_len(db_bytes).unwrap();

    let member = RosterMember {
        role: "supervisor".into(),
        position: "supervisor".into(),
        engine: Some("agy".into()),
        hc_term: Some("t-sup".into()),
        native_id: Some("sess-agy-1".into()),
        home: Some(proj_root.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let obs = TerminalObservation {
        cwd: Some(proj_root.to_string_lossy().into_owned()),
        labels: BTreeMap::from([
            ("agent_panel.account_home".into(), account_home.to_string_lossy().into_owned()),
            ("agent_panel.session_id".into(), "sess-agy-1".into()),
        ]),
        ..Default::default()
    };
    let io: Arc<dyn TerminalIo> = Arc::new(NoopTerminalIo);
    let mail: Arc<dyn MailSender> = Arc::new(NoopMailSender);

    // 1. Production measure_storage_default measures 80 MB DB from account_home != proj_root.
    let measured = measure_storage_default(&member, &obs, Path::new("/proc"), &io, &mail)
        .expect("agy storage must be measured from account_home");
    assert_eq!(measured.db_bytes, Some(db_bytes as f64));

    let settings = RotateSettings::default();
    let env: HashMap<String, String> = HashMap::new();
    let sent: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_c = Arc::clone(&sent);
    let seq = Arc::new(Mutex::new(0u32));
    let send_fn = move |to: &str, args: &[String]| -> Option<String> {
        let mut n = seq.lock().unwrap();
        *n += 1;
        sent_c.lock().unwrap().push((to.to_string(), args.to_vec()));
        Some(format!("m-c1697-{}", *n))
    };
    let (member_m, obs_m, io_m, mail_m) = (member.clone(), obs.clone(), Arc::clone(&io), Arc::clone(&mail));
    let measure_fn = move || measure_storage_default(&member_m, &obs_m, Path::new("/proc"), &io_m, &mail_m);
    let check_busy_fn = || false;
    let mut st = json!({});
    let t0: i64 = 1_700_000_000_000;

    // 2. Busy at t0 -> immediate send_require (no idle wait) and enters collect_over_thresholds immediately.
    let out1 = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: proj_root.clone(), member: &member, position: Some("supervisor".into()),
        is_s_mode: false, native_id: Some("sess-agy-1".into()), settings: settings.clone(),
        seat_idle: false, check_idle_fn: Some(&check_busy_fn), measure_storage: Some(&measure_fn),
        read_mail_fn: None, send_typed_fn: Some(&send_fn), on_event: None,
        st: &mut st, now_ms: t0, env: Some(&env), kick_fn: None,
    });
    assert_eq!(out1.action, "send_require");
    let req_id = out1.letter_id.clone().expect("require letter id");
    assert!(
        sent.lock().unwrap().iter().any(|(to, args)| to == "supervisor" && args.iter().any(|a| a == "rotate_require")),
        "must send rotate_require to supervisor immediately while busy"
    );

    let reg_path = td.path().join("registry.json");
    fs::write(&reg_path, json!({ "projects": [{ "dir": proj_root.to_string_lossy() }] }).to_string()).unwrap();
    let over_items = collect_over_thresholds(&reg_path, &env, t0 + 5_000, &td.path().join("rs.json"), &io, &mail);
    assert!(
        over_items.iter().any(|it| it.role.as_ref().and_then(|r| r.as_deref()) == Some("supervisor") && it.ratio.flatten().unwrap_or(0.0) >= 1.1),
        "busy agy seat >110% must enter collect_over_thresholds: {over_items:?}"
    );

    // 3. Still busy later: require already sent, no duplicate letter.
    let t_10m = t0 + 10 * 60_000;
    let out2 = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: proj_root.clone(), member: &member, position: Some("supervisor".into()),
        is_s_mode: false, native_id: Some("sess-agy-1".into()), settings: settings.clone(),
        seat_idle: false, check_idle_fn: Some(&check_busy_fn), measure_storage: Some(&measure_fn),
        read_mail_fn: None, send_typed_fn: Some(&send_fn), on_event: None,
        st: &mut st, now_ms: t_10m, env: Some(&env), kick_fn: None,
    });
    assert_eq!(out2.action, "none");

    // 4. After require letter delivered -> holdActive=true, normal mail to supervisor is paused; release clears it.
    let read_delivered = move |_r: &Path, _role: &str, id: &str| -> Option<Value> {
        (id == req_id).then(|| json!({ "state": "delivered", "readAt": t_10m + 1_000 }))
    };
    let _out3 = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: proj_root.clone(), member: &member, position: Some("supervisor".into()),
        is_s_mode: false, native_id: Some("sess-agy-1".into()), settings,
        seat_idle: false, check_idle_fn: Some(&check_busy_fn), measure_storage: Some(&measure_fn),
        read_mail_fn: Some(&read_delivered), send_typed_fn: Some(&send_fn), on_event: None,
        st: &mut st, now_ms: t_10m + 5_000, env: Some(&env), kick_fn: None,
    });
    assert!(is_seat_hold_active_for_rotate(&proj_root, "supervisor", Some("sess-agy-1"), Some(&env), true), "supervisor hold must be active after require delivery");
    assert!(!is_rotate_passable_letter_fields("leader", false, None), "normal mail from leader must be paused during hold");
    assert!(read_rotate_overlimit_state(&proj_root).seats.get("supervisor").is_some_and(|s| s.hold_active));
    let (cleared, _) = release_rotate_overlimit_hold(&proj_root, "supervisor", true).unwrap();
    assert!(cleared && !is_seat_hold_active_for_rotate(&proj_root, "supervisor", Some("sess-agy-1"), Some(&env), true));
}
