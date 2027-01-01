use codinghub_mail::core_send::{
    SendMailParams, allocate_coord_id_core, allocate_next_coord_id_async, send_mail_core,
};
use codinghub_mail::idempotency::{
    IdempotencyOptions, hash_request_payload, read_idempotency_store, with_idempotency_async,
};
use codinghub_mail::mail::{
    EnqueueMailRequest, LogFields, append_fallback_log, append_hold_log_once, append_mail_log,
    apply_hold, create_stash, delete_stashes_for_mail, enqueue_mail, expire_and_notify,
    list_mail_log_volumes, list_mail_roles, list_queue, migrate_legacy_handoffs,
    normalize_native_id, read_mail, read_mail_log_entries, read_own_mailbox,
    rebuild_mail_log_index, release_rotate_overlimit_hold,
    reset_seat_notifications_on_session_change, resolve_read_role, retry_dead_mail, settle_mail,
    supersede_queued_alerts, supervisor_delegation_tail, sweep_delivered, transition_mail,
    with_channel_attempt, write_stdout_line_sync,
};
use codinghub_mail::mail_admin::{
    find_letter_role, list_undelivered, recall_mail, requeue_mail, resolve_admin_caller,
    retry_mail, stashes_for_mail,
};
use codinghub_mail::protocol::{
    AllocateCoordOpts, ProtocolMessageOpts, allocate_next_coord_id, assert_coord_ownership,
    build_external_signed, build_protocol_message, cleanup_coord_reservation, normalize_coord_id,
    normalize_round, normalize_stage, read_coord_claim, sanitize_external_body,
    sanitize_external_summary, supervisor_stage_files, validate_external_sender,
};
use codinghub_mail::send::{parse_send_cli_args, run_send_cli};
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::error::codes;
use serde_json::{Map, Value, json};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;
use tempfile::TempDir;

fn caller_human(cwd: &Path, root: &Path) -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: cwd.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "test".into(),
        pid: Some(100),
        lang: Some("zh".into()),
    }
}

fn caller_seat(seat: &str, pos: &str, term: &str, root: &Path) -> VerifiedCaller {
    VerifiedCaller {
        seat: Some(seat.into()),
        position: Some(pos.into()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some(term.into()),
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "test".into(),
        pid: Some(200),
        lang: Some("zh".into()),
    }
}

fn caller_subcli(root: &Path) -> VerifiedCaller {
    let mut c = caller_seat("supervisor", "supervisor", "t-sup", root);
    c.is_subcli = true;
    c.subcli_job = Some("job-1".into());
    c
}

fn caller_external(cwd: &Path, root: &Path) -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: cwd.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: true,
        source: "external".into(),
        pid: None,
        lang: Some("zh".into()),
    }
}

fn setup_project(mode: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("ledger")).unwrap();
    fs::create_dir_all(root.join("work/stages/001-demo")).unwrap();
    fs::create_dir_all(root.join("work/coordination")).unwrap();
    fs::create_dir_all(root.join("work/verification")).unwrap();
    let roster = format!(
        "# Roster\n\nmode: {mode}\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 |\n|---|---|---|---|---|---|\n| leader | leader | claude | t-lead | — | active |\n| supervisor | supervisor | codex | t-sup | sid-sup-1 | active |\n| supervisor2 | supervisor | opencode | t-sup2 | — | active |\n| verifier | verifier | pi | t-ver | — | active |\n\n## subcli\n| 名字 | 父级名字 | 父级终端 | CLI | 状态 |\n|---|---|---|---|---|\n| sub1 | supervisor | t-sup | pi | running |\n"
    );
    fs::write(root.join("ledger/roster.md"), roster).unwrap();
    fs::write(root.join("ledger/tasks.md"), "# Tasks\n- T1\n").unwrap();
    fs::write(
        root.join("work/stages/001-demo/contract.md"),
        "# 001-demo\n\n## 验收结论\n通过\n",
    )
    .unwrap();
    fs::write(root.join("work/stages/001-demo/submission.md"), "# sub\nok\n").unwrap();
    fs::write(root.join("work/stages/001-demo/execution.md"), "# exe\nok\n").unwrap();
    fs::write(root.join("work/verification/R1-report.md"), "# R1\npass\n").unwrap();
    dir
}

#[tokio::test]
async fn idempotency_hash_replay_conflict_and_expiry() {
    let h1 = hash_request_payload("m", &json!({ "b": 2, "a": 1 }));
    let h2 = hash_request_payload("m", &json!({ "a": 1, "b": 2 }));
    assert_eq!(h1, h2);
    assert_ne!(h1, hash_request_payload("other", &json!({ "a": 1, "b": 2 })));

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let payload = json!({ "x": 1 });
    let opts = IdempotencyOptions::new("mail.send", Some("k1"), &payload);
    let r1 = with_idempotency_async(root, &opts, |_| true, || async { Ok(json!({ "id": "first" })) })
        .await
        .unwrap();
    assert!(!r1.replayed);
    let r2 = with_idempotency_async(root, &opts, |_| true, || async { Ok(json!({ "id": "second" })) })
        .await
        .unwrap();
    assert!(r2.replayed);
    assert_eq!(r2.value, json!({ "id": "first" }));

    let diff = json!({ "x": 2 });
    let bad = IdempotencyOptions::new("mail.send", Some("k1"), &diff);
    let err = with_idempotency_async(root, &bad, |_| true, || async { Ok(json!({})) })
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::IDEMPOTENCY_CONFLICT);
    assert_eq!(err.exit_code, 2);

    let empty_opts = IdempotencyOptions::new("mail.send", Some("   "), &payload);
    let r3 = with_idempotency_async(root, &empty_opts, |_| true, || async { Ok(json!(42)) })
        .await
        .unwrap();
    assert!(!r3.replayed);
    assert_eq!(read_idempotency_store(root).entries.len(), 1);
}

#[test]
fn protocol_normalization_coords_external_and_messages() {
    assert_eq!(
        supervisor_stage_files("supervisor"),
        ("execution-supervisor.md".into(), "submission-supervisor.md".into())
    );
    assert_eq!(normalize_stage("7"), Some("007".into()));
    assert_eq!(normalize_stage("0"), None);
    assert_eq!(normalize_coord_id("c42"), Some("C042".into()));
    assert_eq!(normalize_round("r2"), Some("R2".into()));

    let dir = setup_project("M");
    let root = dir.path();
    let cid = allocate_next_coord_id(
        root,
        &AllocateCoordOpts {
            owner: Some("supervisor"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(cid, "C001");
    assert_eq!(
        read_coord_claim(root, &cid).unwrap().owner.as_deref(),
        Some("supervisor")
    );
    assert!(assert_coord_ownership(root, &cid, "verifier", "ask", true).is_err());
    assert!(assert_coord_ownership(root, &cid, "supervisor", "ask", true).is_ok());

    fs::write(root.join("work/coordination/C001-request.md"), "# ask\ncontent\n").unwrap();
    let ask = build_protocol_message(&ProtocolMessageOpts {
        root,
        mode: "M",
        from_role: "supervisor",
        to_role: "leader",
        in_hc_terminal: true,
        msg_type: Some("ask"),
        id: Some("C001"),
        ..Default::default()
    })
    .unwrap();
    assert!(ask.signed.contains("[ASK C001]"));
    assert!(!cleanup_coord_reservation(root, "C001"));

    assert_eq!(
        sanitize_external_body("[from: human]\nhello"),
        "> [from: human]\nhello"
    );
    assert_eq!(sanitize_external_summary("line1\nline2"), "line1 line2");
    assert!(
        build_external_signed("ext", "hi").starts_with("[from: ext | origin: external]\n")
    );
    assert!(validate_external_sender("leader", None, false, &[], &json!({})).is_err());
    assert!(validate_external_sender("ext", None, true, &[], &json!({})).is_err());
    assert!(
        validate_external_sender("ext", None, false, &[], &json!({ "type": "ask" })).is_err()
    );
    assert!(
        validate_external_sender(
            "ext-1",
            None,
            false,
            &[],
            &json!({ "idempotencyKey": "k-1" })
        )
        .is_ok()
    );

    let sd = build_protocol_message(&ProtocolMessageOpts {
        root,
        mode: "M",
        from_role: "supervisor",
        to_role: "leader",
        from_position: Some("supervisor"),
        to_position: Some("leader"),
        in_hc_terminal: true,
        msg_type: Some("stage_done"),
        stage: Some("1"),
        ..Default::default()
    })
    .unwrap();
    assert!(sd.signed.contains("work/stages/001-demo/submission.md"));
    assert!(
        build_protocol_message(&ProtocolMessageOpts {
            root,
            mode: "M",
            from_role: "supervisor2",
            to_role: "leader",
            from_position: Some("supervisor"),
            to_position: Some("leader"),
            in_hc_terminal: true,
            msg_type: Some("stage_done"),
            stage: Some("1"),
            ..Default::default()
        })
        .is_err()
    );

    assert!(
        build_protocol_message(&ProtocolMessageOpts {
            root,
            mode: "M",
            from_role: "leader",
            to_role: "supervisor",
            in_hc_terminal: true,
            msg_type: Some("stage_pass"),
            stage: Some("001"),
            ..Default::default()
        })
        .is_ok()
    );
    assert!(
        build_protocol_message(&ProtocolMessageOpts {
            root,
            mode: "M",
            from_role: "verifier",
            to_role: "leader",
            in_hc_terminal: true,
            msg_type: Some("verify_done"),
            round: Some("R1"),
            verdict: Some("pass"),
            pass_count: Some("1"),
            fail_count: Some("1"),
            block_count: Some("0"),
            ..Default::default()
        })
        .is_err()
    );
    let wd = build_protocol_message(&ProtocolMessageOpts {
        root,
        mode: "M",
        from_role: "watchdog",
        to_role: "leader",
        msg_type: Some("watchdog_alert"),
        code: Some("stuck"),
        role: Some("supervisor"),
        ..Default::default()
    })
    .unwrap();
    assert!(wd.is_watchdog);
    assert!(wd.signed.contains("supervisor"));
}

#[test]
fn mail_lifecycle_logs_hold_session_reset_and_read() {
    let dir = setup_project("M");
    let root = dir.path();
    assert_eq!(normalize_native_id(Some("—")), None);

    // write_stdout_line_sync writes full UTF-8 line to a real fd
    let out_file = root.join("stdout_line.txt");
    let fh = fs::File::create(&out_file).unwrap();
    write_stdout_line_sync("hello 邮局", fh.as_raw_fd()).unwrap();
    drop(fh);
    assert_eq!(fs::read_to_string(&out_file).unwrap(), "hello 邮局\n");

    let r1 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            msg_type: Some("stage_dispatch".into()),
            signed: "[from: leader] hello".into(),
            now: Some(1_700_000_000_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!r1.deduped);
    let dup = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            msg_type: Some("stage_dispatch".into()),
            signed: "[from: leader] hello".into(),
            now: Some(1_700_000_000_001),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(dup.deduped);
    assert_eq!(dup.id, r1.id);

    let r2 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] hello".into(),
            bound_native_id: Some("sid-A".into()),
            now: Some(1_700_000_000_002),
            ..Default::default()
        },
    )
    .unwrap();
    let r3 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] hello".into(),
            bound_native_id: Some("sid-B".into()),
            now: Some(1_700_000_000_003),
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(r2.id, r3.id);

    let (app1, _) = append_hold_log_once(
        root,
        "supervisor",
        &r1.id,
        "busy",
        "leader",
        Some(1_700_000_000_010),
    )
    .unwrap();
    let (app2, _) = append_hold_log_once(
        root,
        "supervisor",
        &r1.id,
        "busy",
        "leader",
        Some(1_700_000_000_011),
    )
    .unwrap();
    assert!(app1 && !app2);

    let rec = read_mail(root, "supervisor", &r1.id).unwrap();
    let trail = with_channel_attempt(&rec, "claude-socket", false, "env_missing");
    let trail_val = serde_json::to_value(&trail).unwrap();
    assert!(
        append_fallback_log(root, "leader", "supervisor", &r1.id, &trail, true).unwrap()
    );
    let mut patch = Map::new();
    patch.insert("fallbackTrail".into(), trail_val);
    patch.insert("deliveredAt".into(), Value::from(1_700_000_000_050i64));
    let _ = settle_mail(root, "supervisor", &r1.id, patch, None).unwrap();

    let tail = supervisor_delegation_tail(root, "supervisor", &rec, None).unwrap();
    assert!(tail.contains("codinghub subcli"));

    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    assert_eq!(resolve_read_role(Some(&sup)).unwrap(), "supervisor");
    assert!(resolve_read_role(None).is_err());

    let out = read_own_mailbox(
        root,
        "supervisor",
        Some(&sup),
        Some(1_700_000_000_100),
        None,
        None,
    )
    .unwrap();
    assert!(out.ok);
    // r2 deduplicated onto r1, so the mailbox holds 2 distinct letters (r1, r3).
    assert_eq!(out.delivered.len(), 2);
    assert!(list_queue(root, "supervisor").is_empty());

    let mut back = Map::new();
    back.insert("state".into(), Value::from("queued"));
    assert!(
        transition_mail(root, "supervisor", &r1.id, back, Some("queue"))
            .unwrap()
            .is_none()
    );

    let _ = append_mail_log(
        root,
        "supervisor",
        "info",
        LogFields {
            from: "watchdog",
            to: "supervisor",
            id: &r1.id,
            reason: "check",
            extra: "",
            now: Some(1_700_000_000_200),
        },
        Some(2),
    )
    .unwrap();
    assert!(!list_mail_log_volumes(root, "supervisor").is_empty());
    assert!(!rebuild_mail_log_index(root, "supervisor").unwrap().is_empty());
    assert!(!read_mail_log_entries(root, "supervisor").is_empty());

    let exp = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "supervisor".into(),
            to: "leader".into(),
            signed: "[from: supervisor] old".into(),
            now: Some(1_700_000_000_000),
            ttl_ms: Some(10),
            ..Default::default()
        },
    )
    .unwrap();
    let (expired, _, alarmed) = expire_and_notify(root, Some(1_700_000_001_000)).unwrap();
    assert_eq!(expired, 1);
    assert_eq!(alarmed, 1);
    let human = caller_human(root, root);
    assert!(retry_dead_mail(root, "leader", &exp.id, Some(&sup), None).is_err());
    let reopened = retry_dead_mail(root, "leader", &exp.id, Some(&human), None).unwrap();
    assert_eq!(reopened.get("state").and_then(Value::as_str), Some("queued"));

    assert_eq!(
        sweep_delivered(root, Some(1_700_000_000_100 + 8 * 86_400_000)).unwrap(),
        2
    );

    let a1 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "leader".into(),
            msg_type: Some("watchdog_alert".into()),
            signed: "[from: watchdog] a1".into(),
            now: Some(1_700_000_002_000),
            ..Default::default()
        },
    )
    .unwrap();
    let a2 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "leader".into(),
            msg_type: Some("watchdog_alert".into()),
            signed: "[from: watchdog] a2".into(),
            now: Some(1_700_000_002_001),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        read_mail(root, "leader", &a1.id)
            .unwrap()
            .get("deadReason")
            .and_then(Value::as_str),
        Some("superseded")
    );
    assert!(supersede_queued_alerts(root, "leader", "watchdog_alert", &a2.id).is_empty());

    let _ = apply_hold(
        root,
        "leader",
        &a2.id,
        "awaiting_rotate",
        Some(1_700_000_002_100),
        Map::new(),
    )
    .unwrap();
    let (_, released) = release_rotate_overlimit_hold(root, "leader", true).unwrap();
    assert_eq!(released, 1);

    let scoped = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "watchdog".into(),
            to: "verifier".into(),
            signed: "[from: watchdog] scoped".into(),
            session_scoped: true,
            bound_native_id: Some("old-sid".into()),
            now: Some(1_700_000_003_000),
            ..Default::default()
        },
    )
    .unwrap();
    let (cancelled, _) = reset_seat_notifications_on_session_change(
        root,
        "verifier",
        Some("old-sid"),
        Some("new-sid"),
        None,
        true,
        "superseded_by_rotate",
    );
    assert_eq!(cancelled, vec![scoped.id]);

    let stash_id = create_stash(
        root,
        "verifier",
        Some("t-ver"),
        "draft text",
        "stashed",
        Some("m1"),
        Some("pi"),
        None,
        Some(true),
    )
    .unwrap();
    assert_eq!(stashes_for_mail(root, "verifier", "m1"), vec![stash_id]);
    assert_eq!(delete_stashes_for_mail(root, "verifier", "m1").unwrap(), 1);

    fs::create_dir_all(root.join("work/handoffs/verifier/.inbox")).unwrap();
    fs::write(
        root.join("work/handoffs/verifier/.inbox/old.json"),
        json!({
            "from": "leader",
            "to": "verifier",
            "signed": "[from: leader] mig",
            "ts": 1_700_000_004_000i64
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        root.join("work/handoffs/verifier/.stashed-draft.txt"),
        "legacy draft",
    )
    .unwrap();
    let mig = migrate_legacy_handoffs(root, "verifier").unwrap();
    assert_eq!((mig.letters, mig.stashes, mig.skipped, mig.failed), (1, 1, 0, 0));
    assert!(list_mail_roles(root).contains(&"verifier".to_string()));
    assert!(!list_queue(root, "verifier").is_empty());
}

#[tokio::test]
async fn mail_admin_core_send_and_cli_enforce_verified_caller() {
    let dir = setup_project("M");
    let root = dir.path();
    let human = caller_human(root, root);
    let leader = caller_seat("leader", "leader", "t-lead", root);
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    let subcli = caller_subcli(root);
    let ext = caller_external(root, root);

    assert_eq!(
        resolve_admin_caller(root, None).unwrap_err().code,
        codes::CALLER_UNVERIFIED
    );
    assert_eq!(
        resolve_admin_caller(root, Some(&subcli)).unwrap_err().code,
        codes::SUBCLI_FORBIDDEN
    );
    assert_eq!(
        resolve_admin_caller(root, Some(&ext)).unwrap_err().code,
        codes::ROLE_FORBIDDEN
    );
    assert_eq!(
        resolve_admin_caller(root, Some(&sup)).unwrap_err().code,
        codes::ROLE_FORBIDDEN
    );
    assert!(resolve_admin_caller(root, Some(&leader)).is_ok());
    assert!(resolve_admin_caller(root, Some(&human)).unwrap().host);

    // Async coord allocation & idempotent core allocation
    let async_cid = allocate_next_coord_id_async(
        root,
        &AllocateCoordOpts {
            owner: Some("leader"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(async_cid, "C001");
    let c1 = allocate_coord_id_core(root, Some(&sup), Some("alloc-1"))
        .await
        .unwrap();
    let c2 = allocate_coord_id_core(root, Some(&sup), Some("alloc-1"))
        .await
        .unwrap();
    assert_eq!(c1.coord_id, "C002");
    assert_eq!(c1.coord_id, c2.coord_id);
    assert!(c2.replayed);

    // send_mail_core with relative --file resolves from caller.cwd (inside work/coordination)
    let custom_cwd = root.join("work/coordination");
    fs::write(custom_cwd.join("msg.txt"), "hello from caller cwd").unwrap();
    let human_cwd = caller_human(&custom_cwd, root);
    let sent = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            file: Some("msg.txt".into()),
            ..Default::default()
        },
        Some(&human_cwd),
        Some(&|_| false),
    )
    .await
    .unwrap();
    assert_eq!(sent.target_live, Some(false));
    assert_eq!(find_letter_role(root, &sent.id).unwrap(), "supervisor");

    // Empty cwd rejects relative --file
    let empty_cwd_human = caller_human(Path::new(""), root);
    assert_eq!(
        send_mail_core(
            root,
            &SendMailParams {
                to: "supervisor".into(),
                file: Some("msg.txt".into()),
                ..Default::default()
            },
            Some(&empty_cwd_human),
            None,
        )
        .await
        .unwrap_err()
        .code,
        codes::INVALID_PARAMS
    );

    // Missing caller / subcli rejected
    assert_eq!(
        send_mail_core(root, &SendMailParams::default(), None, None)
            .await
            .unwrap_err()
            .code,
        codes::CALLER_UNVERIFIED
    );
    assert_eq!(
        send_mail_core(root, &SendMailParams::default(), Some(&subcli), None)
            .await
            .unwrap_err()
            .code,
        codes::SUBCLI_FORBIDDEN
    );

    // mail-admin list / retry / recall / requeue
    let rows = list_undelivered(root, Some(&leader), None).unwrap();
    assert_eq!(rows.len(), 1);
    let ret = retry_mail(root, "supervisor", &sent.id, Some(&leader), None).unwrap();
    assert!(ret.ok);
    let rec = recall_mail(root, "supervisor", &sent.id, Some(&leader)).unwrap();
    assert!(rec.ok);
    assert_eq!(rec.dead_reason.as_deref(), Some("recalled"));
    let rec_idem = recall_mail(root, "supervisor", &sent.id, Some(&leader)).unwrap();
    assert!(rec_idem.ok && rec_idem.idempotent);
    let req = requeue_mail(root, "supervisor", &sent.id, Some(&leader), None, None).unwrap();
    assert!(req.ok);
    assert_eq!(req.state.as_deref(), Some("queued"));

    // send_mail_core --wait timeout
    let timed = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            msg_type: Some("stage_dispatch".into()),
            stage: Some("001".into()),
            wait: true,
            wait_timeout_ms: Some(10),
            wait_poll_ms: Some(5),
            ..Default::default()
        },
        Some(&leader),
        None,
    )
    .await
    .unwrap();
    assert_eq!(timed.wait_status, "timeout");

    // send.rs CLI parsing & execution
    assert!(parse_send_cli_args(&["--stage".into(), "-bad".into()]).is_err());
    let cli_next = run_send_cli(&["--next-id".into()], Some(&leader), None)
        .await
        .unwrap();
    assert_eq!(cli_next.stdout, "C003");
    let cli_help = run_send_cli(&["--help".into()], None, None).await.unwrap();
    assert!(cli_help.stdout.contains("codinghub send"));
}

#[test]
fn multi_process_coord_id_worker_helper() {
    let Ok(root_str) = std::env::var("CODINGHUB_COORD_WORKER_ROOT") else {
        return;
    };
    let count: usize = std::env::var("CODINGHUB_COORD_WORKER_COUNT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let root = Path::new(&root_str);
    for _ in 0..count {
        let cid = allocate_next_coord_id(
            root,
            &AllocateCoordOpts {
                owner: Some("worker"),
                ..Default::default()
            },
        )
        .expect("worker allocate");
        println!("COORD_ID:{cid}");
    }
}

#[test]
fn multi_process_coord_id_200_zero_collisions() {
    use std::collections::HashSet;
    use std::process::Command;

    let dir = setup_project("M");
    let root = dir.path();
    let exe = std::env::current_exe().expect("current_exe");

    let mut children = Vec::new();
    for _ in 0..10 {
        let child = Command::new(&exe)
            .args([
                "--exact",
                "multi_process_coord_id_worker_helper",
                "--nocapture",
            ])
            .env("CODINGHUB_COORD_WORKER_ROOT", root)
            .env("CODINGHUB_COORD_WORKER_COUNT", "20")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn worker");
        children.push(child);
    }

    let mut ids = Vec::new();
    for child in children {
        let out = child.wait_with_output().expect("wait worker");
        assert!(
            out.status.success(),
            "worker failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some(cid) = line.strip_prefix("COORD_ID:") {
                ids.push(cid.trim().to_string());
            }
        }
    }
    assert_eq!(ids.len(), 200, "expected 200 allocated coord IDs");
    let unique: HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), 200, "zero collisions across 200 IDs");
    let seq = fs::read_to_string(root.join("work/coordination/.coord-id.seq")).unwrap();
    assert_eq!(seq.trim(), "200");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let claim_mode = fs::metadata(root.join("work/coordination/.coord-claims/C001.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        // `open(..., 0o644)` is masked by process umask (e.g. 0o022 -> 0o644, 0o077 -> 0o600).
        assert!(
            claim_mode == 0o644 || claim_mode == 0o600,
            "unexpected claim mode: {claim_mode:o}"
        );
    }
}

#[tokio::test]
async fn idempotency_concurrent_same_key_conflict_and_fifo_pruning() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let dir = setup_project("M");
    let root = dir.path().to_path_buf();

    // 1. Concurrent same-key coalescing: 6 tasks, closure runs strictly once.
    let calls = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(6));
    let mut handles = Vec::new();
    for i in 0..6 {
        let r = root.clone();
        let c = calls.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            let payload = json!({ "op": "same" });
            let opts = IdempotencyOptions::new("test.coalesce", Some("k-same"), &payload);
            with_idempotency_async(
                &r,
                &opts,
                |_| true,
                move || async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(json!({ "winner": i }))
                },
            )
            .await
            .unwrap()
        }));
    }
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.unwrap());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "must execute strictly once");
    assert_eq!(results.iter().filter(|r| !r.replayed).count(), 1);
    assert_eq!(results.iter().filter(|r| r.replayed).count(), 5);
    let first_val = &results[0].value;
    assert!(results.iter().all(|r| &r.value == first_val));

    // 2. Different payload hash while in-flight returns IDEMPOTENCY_CONFLICT immediately.
    let started_notify = Arc::new(tokio::sync::Notify::new());
    let conflict_calls = Arc::new(AtomicUsize::new(0));
    let r1 = root.clone();
    let sn = started_notify.clone();
    let slow = tokio::spawn(async move {
        let payload = json!({ "op": "slow-1" });
        let opts = IdempotencyOptions::new("test.conflict", Some("k-flight"), &payload);
        with_idempotency_async(
            &r1,
            &opts,
            |_| true,
            move || async move {
                sn.notify_one();
                tokio::time::sleep(Duration::from_millis(120)).await;
                Ok(json!({ "ok": 1 }))
            },
        )
        .await
        .unwrap()
    });
    started_notify.notified().await;
    let t0 = Instant::now();
    let diff_payload = json!({ "op": "different-2" });
    let diff_opts = IdempotencyOptions::new("test.conflict", Some("k-flight"), &diff_payload);
    let cc = conflict_calls.clone();
    let conflict_err = with_idempotency_async(
        &root,
        &diff_opts,
        |_| true,
        move || async move {
            cc.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "bad": 2 }))
        },
    )
    .await
    .unwrap_err();
    assert_eq!(conflict_err.code, codes::IDEMPOTENCY_CONFLICT);
    assert_eq!(conflict_err.exit_code, 2);
    assert_eq!(conflict_calls.load(Ordering::SeqCst), 0);
    assert!(
        t0.elapsed() < Duration::from_millis(80),
        "conflict must return immediately without waiting for slow in-flight call"
    );
    let _ = slow.await.unwrap();

    // 3. FIFO pruning by insertion order (NOT alphabetical key name).
    let prune_dir = TempDir::new().unwrap();
    let pr = prune_dir.path();
    for key in ["z-first", "m-second", "a-third"] {
        let p = json!({ "k": key });
        let mut opts = IdempotencyOptions::new("test.prune", Some(key), &p);
        opts.max_entries = 2;
        with_idempotency_async(pr, &opts, |_| true, move || async move {
            Ok(json!({ "k": key }))
        })
        .await
        .unwrap();
    }
    let store = read_idempotency_store(pr);
    assert_eq!(store.entries.len(), 2);
    assert!(!store.entries.contains_key("test.prune\0z-first"));
    assert!(store.entries.contains_key("test.prune\0m-second"));
    assert!(store.entries.contains_key("test.prune\0a-third"));

    // 4. Async concurrent send_mail_core with same idempotency key enqueues strictly once.
    let human = caller_human(&root, &root);
    let params = SendMailParams {
        to: "supervisor".into(),
        free_text: vec!["concurrent hello".into()],
        idempotency_key: Some("send-idem-1".into()),
        ..Default::default()
    };
    let (s1, s2, s3, s4) = tokio::join!(
        send_mail_core(&root, &params, Some(&human), None),
        send_mail_core(&root, &params, Some(&human), None),
        send_mail_core(&root, &params, Some(&human), None),
        send_mail_core(&root, &params, Some(&human), None),
    );
    let s1 = s1.unwrap();
    let s2 = s2.unwrap();
    let s3 = s3.unwrap();
    let s4 = s4.unwrap();
    assert_eq!(s1.mail_id, s2.mail_id);
    assert_eq!(s1.mail_id, s3.mail_id);
    assert_eq!(s1.mail_id, s4.mail_id);
    assert_eq!(list_queue(&root, "supervisor").len(), 1);
}

#[test]
fn read_own_mailbox_output_callback_failure_and_watch_rearm() {
    use codinghub_mail::mail::{build_watch_rearm_instruction, read_own_mailbox_with_output};

    let dir = setup_project("M");
    let root = dir.path();

    // Enqueue 3 distinct letters to supervisor.
    let l1 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] letter-1".into(),
            now: Some(1_700_000_000_001),
            ..Default::default()
        },
    )
    .unwrap();
    let l2 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] letter-2".into(),
            now: Some(1_700_000_000_002),
            ..Default::default()
        },
    )
    .unwrap();
    let l3 = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] letter-3".into(),
            now: Some(1_700_000_000_003),
            ..Default::default()
        },
    )
    .unwrap();

    // Fail output callback on letter 2 -> letter 1 delivered, letters 2 & 3 stay in queue!
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    let mut streamed = Vec::new();
    let partial = read_own_mailbox_with_output(
        root,
        "supervisor",
        Some(&sup),
        Some(1_700_000_000_100),
        None,
        None,
        |line| {
            if line.contains(&l2.id) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pipe broken",
                ));
            }
            streamed.push(line.to_string());
            Ok(())
        },
    )
    .unwrap();
    assert!(!partial.ok);
    assert_eq!(partial.delivered, vec![l1.id.clone()]);
    assert_eq!(partial.failed_id.as_deref(), Some(l2.id.as_str()));
    assert_eq!(partial.error.as_deref(), Some("output_failed"));
    assert!(
        partial
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("pipe broken")
    );
    assert_eq!(partial.remaining, 2);

    // Verify delivered file for l1 and queue contents for l2 & l3.
    let delivered_l1 = read_mail(root, "supervisor", &l1.id).unwrap();
    assert_eq!(delivered_l1["state"], "delivered");
    assert_eq!(delivered_l1["readAt"], 1_700_000_000_100i64);
    assert_eq!(delivered_l1["deliveredAt"], 1_700_000_000_100i64);
    assert!(delivered_l1["holdReason"].is_null());
    let queued_ids: Vec<String> = list_queue(root, "supervisor")
        .iter()
        .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert_eq!(queued_ids, vec![l2.id.clone(), l3.id.clone()]);

    // Read remaining 2 letters cleanly and verify exact output + mail.log fields.
    let mut streamed2 = Vec::new();
    let full = read_own_mailbox_with_output(
        root,
        "supervisor",
        Some(&sup),
        Some(1_700_000_000_200),
        None,
        None,
        |line| {
            streamed2.push(line.to_string());
            Ok(())
        },
    )
    .unwrap();
    assert!(full.ok);
    assert_eq!(full.delivered, vec![l2.id.clone(), l3.id.clone()]);
    assert!(streamed2[0].contains("# 邮局未读信（supervisor，2 封）"));
    assert!(streamed2.iter().any(|l| l == &format!("===== {} | from leader =====", l2.id)));
    assert!(streamed2.iter().any(|l| l == "[from: leader] letter-2"));
    assert!(streamed2.iter().any(|l| l == "（已读 2 封）"));

    let entries = read_mail_log_entries(root, "supervisor");
    let read_entries: Vec<_> = entries.iter().filter(|e| e.event == "read").collect();
    assert_eq!(read_entries.len(), 3);
    assert_eq!(read_entries[0].from, "leader");
    assert_eq!(read_entries[0].to, "supervisor");
    assert_eq!(read_entries[0].id, l1.id);

    // Watch rearm instruction from engines.json (omp has watch enabled; claude does not).
    let engines_json = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/engines.json");
    let omp_dir = setup_project("M");
    let omp_root = omp_dir.path();
    fs::write(
        omp_root.join("ledger/roster.md"),
        "# Roster\n\n## 模式\nM 模式\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 |\n|---|---|---|---|---|---|\n| leader | leader | claude | t-lead | — | active |\n| supervisor | supervisor | omp | t-sup | — | active |\n",
    )
    .unwrap();
    let rearm_omp = build_watch_rearm_instruction(omp_root, "supervisor", None, Some(&engines_json));
    let instr = rearm_omp.expect("omp should produce watch rearm instruction");
    assert!(instr.contains("[读信即续挂]"));
    assert!(instr.contains("CODINGHUB_WATCH_DIR="));
    assert!(instr.contains("watch-once.sh"));
    assert!(!instr.contains(" node "));
    assert!(instr.contains("notify=\"^NEWMAIL\""));
    let rearm_claude = build_watch_rearm_instruction(omp_root, "leader", None, Some(&engines_json));
    assert!(rearm_claude.is_none());
}

#[test]
fn expiry_to_dead_letter_notification_and_watchdog_local_tz() {
    let dir = setup_project("M");
    let root = dir.path();
    // 1. Non-leader letter expires -> moved to dead/ + mail_dead notification sent to leader.
    let exp_ver = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "supervisor".into(),
            to: "verifier".into(),
            signed: "[from: supervisor] expire-ver".into(),
            now: Some(1_700_000_000_000),
            ttl_ms: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    // 2. Leader letter expires -> moved to dead/ + local-timezone mail_dead row in watchdog.md.
    let exp_lead = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "supervisor".into(),
            to: "leader".into(),
            signed: "[from: supervisor] expire-lead".into(),
            now: Some(1_700_000_000_001),
            ttl_ms: Some(100),
            ..Default::default()
        },
    )
    .unwrap();

    let (expired, notified, alarmed) = expire_and_notify(root, Some(1_700_000_005_000)).unwrap();
    assert_eq!((expired, notified, alarmed), (2, 1, 1));

    // Dead letters moved to dead/
    let dead_ver = read_mail(root, "verifier", &exp_ver.id).unwrap();
    assert_eq!(dead_ver["state"], "dead");
    assert_eq!(dead_ver["deadReason"], "expired");
    let dead_lead = read_mail(root, "leader", &exp_lead.id).unwrap();
    assert_eq!(dead_lead["state"], "dead");
    assert_eq!(dead_lead["deadReason"], "expired");

    // Notification mail enqueued to leader for verifier's expired letter
    let leader_q = list_queue(root, "leader");
    assert_eq!(leader_q.len(), 1);
    assert_eq!(leader_q[0]["from"], "watchdog");
    assert_eq!(leader_q[0]["type"], "mail_dead");
    assert!(
        leader_q[0]["signed"]
            .as_str()
            .unwrap()
            .contains(&exp_ver.id)
    );

    // watchdog.md line uses local timezone (chrono::Local), NOT UTC.
    let wd_text = fs::read_to_string(root.join("work/status/watchdog.md")).unwrap();
    let local_prefix = chrono::Local::now().format("%Y-%m-%d %H:").to_string();
    assert!(
        wd_text.contains("mail_dead")
            && wd_text.contains(&exp_lead.id)
            && wd_text.contains(&local_prefix),
        "watchdog.md should contain local-timezone mail_dead row; got:\n{wd_text}"
    );
}

#[tokio::test]
async fn security_rejections_external_send_and_error_preservation() {
    use codinghub_mail::mail::with_log_lock;

    let dir = setup_project("M");
    let root = dir.path();
    let human = caller_human(root, root);
    let leader = caller_seat("leader", "leader", "t-lead", root);
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    let ext = caller_external(root, root);
    let seatless = VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "unresolved".into(),
        pid: Some(999),
        lang: Some("zh".into()),
    };
    let seatless_hc = VerifiedCaller {
        hc_term: Some("t-anon-9".into()),
        ..seatless.clone()
    };

    // Full external send flow -> read_own_mailbox shows [external] header.
    let ext_sent = send_mail_core(
        root,
        &SendMailParams {
            to: "leader".into(),
            external_from: Some("ext-peer".into()),
            summary: Some("sync status".into()),
            idempotency_key: Some("ext-flow-1".into()),
            free_text: vec!["hello from ext".into()],
            ..Default::default()
        },
        Some(&ext),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ext_sent.from, "ext-peer");
    let ext_read = read_own_mailbox(root, "leader", Some(&leader), None, None, None).unwrap();
    assert!(ext_read.ok);
    assert!(
        ext_read
            .lines
            .iter()
            .any(|l| l.contains(&format!("===== {} | from ext-peer [external] =====", ext_sent.id)))
    );

    // Item 3: read_own_mailbox rejects external, cross-seat, and seatless callers; allows host human.
    let e_ext_read = read_own_mailbox(root, "leader", Some(&ext), None, None, None).unwrap_err();
    assert_eq!(e_ext_read.code, codes::ROLE_FORBIDDEN);
    assert_eq!(e_ext_read.exit_code, 2);

    let e_cross = read_own_mailbox(root, "leader", Some(&sup), None, None, None).unwrap_err();
    assert_eq!(e_cross.code, codes::ROLE_FORBIDDEN);
    assert_eq!(e_cross.exit_code, 2);

    let e_seatless =
        read_own_mailbox(root, "leader", Some(&seatless), None, None, None).unwrap_err();
    assert_eq!(e_seatless.code, codes::ROLE_UNMAPPED);
    assert_eq!(e_seatless.exit_code, 2);

    assert!(read_own_mailbox(root, "leader", Some(&human), None, None, None).is_ok());

    // Item 4: list_undelivered enforces resolve_admin_caller.
    assert_eq!(
        list_undelivered(root, Some(&ext), None).unwrap_err().code,
        codes::ROLE_FORBIDDEN
    );
    assert_eq!(
        list_undelivered(root, Some(&sup), None).unwrap_err().code,
        codes::ROLE_FORBIDDEN
    );
    assert_eq!(
        list_undelivered(root, None, None).unwrap_err().code,
        codes::CALLER_UNVERIFIED
    );
    assert!(list_undelivered(root, Some(&human), None).is_ok());
    assert!(list_undelivered(root, Some(&leader), None).is_ok());

    // Item 5: stash migration does NOT delete .stashed-draft.txt when create_stash fails.
    let stash_dir_blocker = root.join("work/mail/supervisor/.stash");
    fs::create_dir_all(root.join("work/mail/supervisor")).unwrap();
    fs::write(&stash_dir_blocker, "not-a-directory").unwrap();
    let draft_file = root.join("work/handoffs/supervisor/.stashed-draft.txt");
    fs::create_dir_all(draft_file.parent().unwrap()).unwrap();
    fs::write(&draft_file, "keep me safe").unwrap();
    let mig_fail = migrate_legacy_handoffs(root, "supervisor").unwrap();
    assert_eq!(mig_fail.stashes, 0);
    assert_eq!(mig_fail.failed, 1);
    assert!(!mig_fail.errors.is_empty());
    assert!(
        draft_file.exists(),
        "original draft must NOT be deleted when create_stash fails"
    );
    fs::remove_file(&stash_dir_blocker).unwrap();

    // Item 6: external or seatless callers specifying --from watchdog/human/leader MUST be rejected.
    for fake_from in ["watchdog", "human", "leader"] {
        let p = SendMailParams {
            to: "supervisor".into(),
            from: Some(fake_from.into()),
            free_text: vec!["spoofed".into()],
            ..Default::default()
        };
        let e1 = send_mail_core(root, &p, Some(&ext), None).await.unwrap_err();
        assert_eq!(e1.code, codes::ROLE_FORBIDDEN);
        assert_eq!(e1.exit_code, 2);

        let e2 = send_mail_core(root, &p, Some(&seatless), None).await.unwrap_err();
        assert_eq!(e2.code, codes::ROLE_FORBIDDEN);
        assert_eq!(e2.exit_code, 2);
    }

    // Item 8: seatless caller records terminal name as coord ID owner (never empty string).
    let alloc = allocate_coord_id_core(root, Some(&seatless_hc), None)
        .await
        .unwrap();
    assert_eq!(alloc.owner.as_deref(), Some("t-anon-9"));
    assert_eq!(
        read_coord_claim(root, &alloc.coord_id)
            .unwrap()
            .owner
            .as_deref(),
        Some("t-anon-9")
    );

    // Item 9: --project-root without ledger/roster.md fails with "找不到项目根" (exit 2)
    // and does NOT create work/coordination.
    let empty_dir = TempDir::new().unwrap();
    let empty_err = run_send_cli(
        &[
            "--next-id".into(),
            "--project-root".into(),
            empty_dir.path().display().to_string(),
        ],
        Some(&human),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(empty_err.code, codes::INVALID_PARAMS);
    assert_eq!(empty_err.exit_code, 2);
    assert!(empty_err.message.contains("找不到项目根"));
    assert!(!empty_dir.path().join("work/coordination").exists());

    // Item 10a: protocol pre-check failure preserves INVALID_PARAMS + exit 4 (NOT NO_MATCH).
    let precheck_err = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            msg_type: Some("stage_dispatch".into()),
            stage: Some("999".into()),
            ..Default::default()
        },
        Some(&leader),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(precheck_err.code, codes::INVALID_PARAMS);
    assert_eq!(precheck_err.exit_code, 4);

    // Item 10b: --wait hitting a dead letter preserves previously emitted output (mail ID).
    let dead_pre = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "verifier".into(),
            signed: "[from: human] will-be-dead".into(),
            now: Some(1_700_000_010_000),
            ..Default::default()
        },
    )
    .unwrap();
    let mut dead_patch = Map::new();
    dead_patch.insert("state".into(), Value::from("dead"));
    dead_patch.insert("deadReason".into(), Value::from("expired"));
    let _ = transition_mail(root, "verifier", &dead_pre.id, dead_patch, Some("dead")).unwrap();
    // Re-send with same signed text won't dedup against dead, so let's wait on a fresh letter
    // transitioned to dead in a background task.
    let root_bg = root.to_path_buf();
    let bg = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        for letter in list_queue(&root_bg, "verifier") {
            if let Some(id) = letter.get("id").and_then(Value::as_str) {
                let mut p = Map::new();
                p.insert("state".into(), Value::from("dead"));
                p.insert("deadReason".into(), Value::from("expired"));
                let _ = transition_mail(&root_bg, "verifier", id, p, Some("dead"));
            }
        }
    });
    let wait_dead_err = send_mail_core(
        root,
        &SendMailParams {
            to: "verifier".into(),
            free_text: vec!["wait-for-dead".into()],
            wait: true,
            wait_timeout_ms: Some(1_000),
            wait_poll_ms: Some(10),
            ..Default::default()
        },
        Some(&human),
        None,
    )
    .await
    .unwrap_err();
    bg.await.unwrap();
    assert_eq!(wait_dead_err.code, codes::MAIL_DEAD);
    assert_eq!(wait_dead_err.exit_code, 4);
    let prior_out = wait_dead_err
        .details
        .as_ref()
        .and_then(|d| d.get("output"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        prior_out.contains("✉ 已投入邮局："),
        "MAIL_DEAD error must preserve previously emitted output; got: {prior_out}"
    );

    // Item 13: mail log lock uses 0o600 permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let lock_path = root.join("work/mail/verifier/log/.mail-log.lock");
        with_log_lock(&lock_path, 1_000, 10_000, || {
            let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            Ok(())
        })
        .unwrap();
    }
}

#[tokio::test]
async fn legacy_mail_wire_format_golden_compat() {
    // Fixed legacy letter + log captured from s192-b2/scripts/mail.mjs (zero `node` spawn).
    const LEGACY_ID: &str = "1700000030000-000000-supervisor";
    const LEGACY_LETTER: &str = r#"{"v":1,"id":"1700000030000-000000-supervisor","ts":1700000030000,"from":"supervisor","to":"leader","type":"stage_done","system":false,"signed":"[from: supervisor] node-to-rust","sha256":"8cc8fbbfdfa11966b314a17988d4c38d4c52ae39234c65a669f3f0af151c004e","expiresAt":1700086430000,"state":"queued","attempts":0,"holdReason":null,"via":null,"deliveredAt":null,"deadReason":null,"stashId":null,"targetTerm":null,"targetEngine":null,"deliveredTerm":null,"deliveredEngine":null}"#;
    const LEGACY_LOG: &str = "1\t2023-11-14T22:13:50.000Z\tsupervisor\tleader\t1700000030000-000000-supervisor\tqueued\t\n2\t2023-11-14T22:13:50.001Z\tsupervisor\tleader\t1700000030000-000000-supervisor\tqueued\tnode_test\n";

    let dir = setup_project("M");
    let root = dir.path();
    fs::create_dir_all(root.join("work/mail/leader/queue")).unwrap();
    fs::create_dir_all(root.join("work/mail/leader/log")).unwrap();
    fs::write(root.join(format!("work/mail/leader/queue/{LEGACY_ID}.json")), LEGACY_LETTER).unwrap();
    fs::write(root.join("work/mail/leader/log/000001-000500.log"), LEGACY_LOG).unwrap();

    // Rust reads legacy-format letter, log, and rebuilds log index losslessly.
    let rec = read_mail(root, "leader", LEGACY_ID).expect("Rust reads legacy letter");
    assert_eq!((rec["v"].as_i64(), rec["signed"].as_str(), rec["sha256"].as_str()), (Some(1), Some("[from: supervisor] node-to-rust"), Some("8cc8fbbfdfa11966b314a17988d4c38d4c52ae39234c65a669f3f0af151c004e")));
    assert_eq!(list_queue(root, "leader").len(), 1);
    assert!(read_mail_log_entries(root, "leader").iter().any(|e| e.id == LEGACY_ID && e.reason == "node_test"));
    assert!(!rebuild_mail_log_index(root, "leader").unwrap().is_empty());

    // Rust-written letter + log match legacy wire format keys & sha256.
    let rust_mail = enqueue_mail(root, &EnqueueMailRequest { from: "supervisor".into(), to: "leader".into(), msg_type: Some("stage_done".into()), signed: "[from: supervisor] node-to-rust".into(), now: Some(1_700_000_030_000), ..Default::default() }).unwrap();
    let rust_rec = read_mail(root, "leader", &rust_mail.id).unwrap();
    assert_eq!((&rust_rec["v"], &rust_rec["sha256"], &rust_rec["expiresAt"]), (&rec["v"], &rec["sha256"], &rec["expiresAt"]));
}

#[tokio::test]
async fn c1428_item1_uses_codinghub_project_roster_rotate_overlimit_and_prompts() {
    // 1. mode: S roster + CJK/emoji headings parsed via codinghub_project::roster
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("ledger")).unwrap();
    fs::write(
        root.join("ledger/roster.md"),
        "# 项目名册 🎉\n\nmode: S\n\n## 成员\n\n\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|---|---|\n\
| leader | leader | claude | t-lead | sid-lead-1 | — | — | local | online | — |\n\
| supervisor | supervisor | codex | t-sup | sid-sup-1 | — | — | local | online | — |\n",
    )
    .unwrap();
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    let admin = resolve_admin_caller(root, Some(&sup)).unwrap();
    assert_eq!(admin.mode, "S", "mode: S must be recognized by codinghub_project::roster");

    // 2. rotate-overlimit state lives at work/runtime/rotate-overlimit.json (not work/status/)
    let runtime_dir = root.join("work/runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::write(
        runtime_dir.join("rotate-overlimit.json"),
        serde_json::to_string_pretty(&json!({
            "v": 1,
            "seats": {
                "supervisor": {
                    "boundNativeId": "sid-sup-1",
                    "holdActive": true,
                    "exemptHold": false,
                    "requireLetterId": "1700000040000-000000-watchdog",
                    "requireDeliveredAtMs": 1_700_000_040_000i64
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Enqueue a normal letter and a human letter for supervisor
    let normal = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] normal-held".into(),
            now: Some(1_700_000_040_100),
            ..Default::default()
        },
    )
    .unwrap();
    let human_msg = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "human".into(),
            to: "supervisor".into(),
            signed: "[from: human] urgent-human".into(),
            now: Some(1_700_000_040_200),
            ..Default::default()
        },
    )
    .unwrap();

    // With matching nativeId and V2 enabled ("1"), human passes while normal is held
    let held_out = read_own_mailbox(
        root,
        "supervisor",
        Some(&sup),
        Some(1_700_000_040_300),
        Some("1"),
        Some("sid-sup-1"),
    )
    .unwrap();
    assert_eq!(held_out.delivered, vec![human_msg.id.clone()]);
    assert_eq!(held_out.held_for_rotate, 1);
    assert!(read_mail(root, "supervisor", &normal.id).is_some());

    // When V2 is disabled ("0"), hold is bypassed and normal letter is delivered
    let v2_off = read_own_mailbox(
        root,
        "supervisor",
        Some(&sup),
        Some(1_700_000_040_400),
        Some("0"),
        Some("sid-sup-1"),
    )
    .unwrap();
    assert_eq!(v2_off.delivered, vec![normal.id.clone()]);
    assert_eq!(v2_off.held_for_rotate, 0);

    // When nativeId has rotated (changed from sid-sup-1 -> sid-sup-2), hold no longer applies
    let after_rot = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] after-rotate".into(),
            now: Some(1_700_000_040_500),
            ..Default::default()
        },
    )
    .unwrap();
    let rot_out = read_own_mailbox(
        root,
        "supervisor",
        Some(&sup),
        Some(1_700_000_040_600),
        Some("1"),
        Some("sid-sup-2"),
    )
    .unwrap();
    assert_eq!(rot_out.delivered, vec![after_rot.id]);
    assert_eq!(rot_out.held_for_rotate, 0);
}

#[tokio::test]
async fn c1439_followup_idempotency_failure_and_cancellation() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();

    // 1. Initiator failure wakes concurrent waiter and allows subsequent retry.
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let r1 = root.clone();
    let s1 = started.clone();
    let rel1 = release.clone();
    let c1 = calls.clone();
    let init_fail = tokio::spawn(async move {
        let payload = json!({ "op": "fail-then-retry" });
        let opts = IdempotencyOptions::new("test.fail", Some("k-fail"), &payload);
        with_idempotency_async::<Value, _, _, _>(&r1, &opts, |_| true, move || async move {
            c1.fetch_add(1, Ordering::SeqCst);
            s1.notify_one();
            rel1.notified().await;
            Err(codinghub_rpc_types::error::CoreRpcError::internal(
                "boom-initiator",
            ))
        })
        .await
    });
    started.notified().await;

    let r2 = root.clone();
    let c2 = calls.clone();
    let waiter = tokio::spawn(async move {
        let payload = json!({ "op": "fail-then-retry" });
        let opts = IdempotencyOptions::new("test.fail", Some("k-fail"), &payload);
        with_idempotency_async::<Value, _, _, _>(&r2, &opts, |_| true, move || async move {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "unexpected": true }))
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    release.notify_one();

    let e_init = init_fail.await.unwrap().unwrap_err();
    let e_wait = waiter.await.unwrap().unwrap_err();
    assert!(e_init.message.contains("boom-initiator"));
    assert!(e_wait.message.contains("boom-initiator"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Subsequent retry succeeds and persists.
    let retry_payload = json!({ "op": "fail-then-retry" });
    let retry_opts = IdempotencyOptions::new("test.fail", Some("k-fail"), &retry_payload);
    let retried = with_idempotency_async(
        &root,
        &retry_opts,
        |_| true,
        || async { Ok(json!({ "ok": "retried" })) },
    )
    .await
    .unwrap();
    assert!(!retried.replayed);
    assert_eq!(retried.value, json!({ "ok": "retried" }));

    // 2. Initiator cancellation/drop: detached work still completes, persists,
    //    delivers real result to concurrent waiter, and replays on subsequent retry.
    let started2 = Arc::new(tokio::sync::Notify::new());
    let cancel_calls = Arc::new(AtomicUsize::new(0));
    let rc1 = root.clone();
    let sc1 = started2.clone();
    let cc1 = cancel_calls.clone();
    let initiator = tokio::spawn(async move {
        let payload = json!({ "op": "cancel-me" });
        let opts = IdempotencyOptions::new("test.cancel", Some("k-cancel"), &payload);
        with_idempotency_async(&rc1, &opts, |_| true, move || async move {
            cc1.fetch_add(1, Ordering::SeqCst);
            sc1.notify_one();
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(json!({ "persisted": "yes" }))
        })
        .await
    });
    started2.notified().await;

    let rc2 = root.clone();
    let cc2 = cancel_calls.clone();
    let waiter2 = tokio::spawn(async move {
        let payload = json!({ "op": "cancel-me" });
        let opts = IdempotencyOptions::new("test.cancel", Some("k-cancel"), &payload);
        with_idempotency_async(&rc2, &opts, |_| true, move || async move {
            cc2.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "wrong": true }))
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(15)).await;
    // Abort the initiator future while work is in flight!
    initiator.abort();
    let _ = initiator.await;

    let w_out = waiter2.await.unwrap().unwrap();
    assert!(w_out.replayed);
    assert_eq!(w_out.value, json!({ "persisted": "yes" }));
    assert_eq!(cancel_calls.load(Ordering::SeqCst), 1);

    // Subsequent retry replays from disk without re-executing.
    let p_after = json!({ "op": "cancel-me" });
    let opts_after = IdempotencyOptions::new("test.cancel", Some("k-cancel"), &p_after);
    let after = with_idempotency_async::<Value, _, _, _>(
        &root,
        &opts_after,
        |_| true,
        || async { panic!("must replay persisted result after initiator cancel") },
    )
    .await
    .unwrap();
    assert!(after.replayed);
    assert_eq!(after.value, json!({ "persisted": "yes" }));
}

#[tokio::test]
async fn c1439_followup_watch_rearm_file_order_test_guard_and_artifacts() {
    use codinghub_mail::channels::watch;
    use codinghub_mail::mail::{
        build_watch_rearm_instruction, read_own_mailbox_with_output, with_log_lock,
    };

    let dir = setup_project("M");
    let root = dir.path();
    let human = caller_human(root, root);
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    let ext = caller_external(root, root);

    // 1. Real read_own_mailbox rearm instruction verbatim match + invalid/disabled params -> None.
    let engines_json = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/engines.json");
    let omp_dir = setup_project("M");
    let omp_root = omp_dir.path();
    fs::write(
        omp_root.join("ledger/roster.md"),
        "# Roster\n\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 |\n|---|---|---|---|---|---|\n| leader | leader | claude | t-lead | — | active |\n| supervisor | supervisor | omp | t-sup | — | active |\n",
    )
    .unwrap();
    let expected_watch_dir = watch::resolve_watch_dir("", Some(omp_root), "supervisor", None);
    let expected_rearm = watch::build_rearm_instruction("omp", &expected_watch_dir, &Map::new())
        .expect("canonical watch rearm");
    let got_rearm = build_watch_rearm_instruction(omp_root, "supervisor", None, Some(&engines_json))
        .expect("mail rearm for omp");
    assert_eq!(got_rearm, expected_rearm);

    // Invalid watch params in custom engines.json -> None; disabled watch -> None.
    let custom_engines = omp_root.join("custom-engines.json");
    fs::write(
        &custom_engines,
        serde_json::to_string_pretty(&json!({
            "engines": {
                "omp": {
                    "mail": {
                        "channels": ["watch"],
                        "channel": {
                            "watch": {
                                "enabled": true,
                                "ackTimeoutMs": "not-a-number"
                            }
                        }
                    }
                },
                "claude": {
                    "mail": {
                        "channels": ["watch"],
                        "channel": {
                            "watch": { "enabled": false }
                        }
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(build_watch_rearm_instruction(omp_root, "supervisor", None, Some(&custom_engines)).is_none());
    assert!(build_watch_rearm_instruction(omp_root, "leader", None, Some(&custom_engines)).is_none());

    // 2. --file validation runs AFTER permission check, and enforces coord/active-stage/non-empty.
    let outside_file = root.join("outside.txt");
    fs::write(&outside_file, "secret outside").unwrap();
    let err_perm_first = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            from: Some("leader".into()),
            file: Some(outside_file.display().to_string()),
            ..Default::default()
        },
        Some(&ext),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_perm_first.code,
        codes::ROLE_FORBIDDEN,
        "permission check must run before --file read"
    );

    // Authorized caller with --file outside work/coordination & active work/stages -> rejected.
    let err_outside = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            file: Some(outside_file.display().to_string()),
            ..Default::default()
        },
        Some(&human),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err_outside.code, codes::INVALID_PARAMS);

    // Empty file inside work/coordination -> rejected.
    let empty_coord = root.join("work/coordination/empty.md");
    fs::write(&empty_coord, "").unwrap();
    let err_empty = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            file: Some(empty_coord.display().to_string()),
            ..Default::default()
        },
        Some(&human),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err_empty.code, codes::INVALID_PARAMS);

    // Valid non-empty file inside work/coordination -> accepted.
    let ok_coord = root.join("work/coordination/note.md");
    fs::write(&ok_coord, "valid coord body").unwrap();
    let sent_file = send_mail_core(
        root,
        &SendMailParams {
            to: "supervisor".into(),
            file: Some(ok_coord.display().to_string()),
            ..Default::default()
        },
        Some(&human),
        None,
    )
    .await
    .unwrap();
    assert!(!sent_file.mail_id.is_empty());

    // 3. Empty-mailbox output callback error returns ok=false, error="output_failed".
    let empty_err_out = read_own_mailbox_with_output(
        root,
        "verifier",
        Some(&human),
        Some(1_700_000_050_000),
        None,
        None,
        |_| Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "empty pipe")),
    )
    .unwrap();
    assert!(!empty_err_out.ok);
    assert_eq!(empty_err_out.error.as_deref(), Some("output_failed"));
    assert!(empty_err_out.detail.as_deref().unwrap_or("").contains("empty pipe"));

    // 4. expire_and_notify when no leader exists in roster -> expired=1, notified=0, alarmed=0.
    let no_lead_dir = TempDir::new().unwrap();
    let nl_root = no_lead_dir.path();
    fs::create_dir_all(nl_root.join("ledger")).unwrap();
    fs::write(
        nl_root.join("ledger/roster.md"),
        "# Roster\n\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 |\n|---|---|---|---|---|---|\n| supervisor | supervisor | codex | t-sup | — | active |\n| verifier | verifier | pi | t-ver | — | active |\n",
    )
    .unwrap();
    let nl_letter = enqueue_mail(
        nl_root,
        &EnqueueMailRequest {
            from: "supervisor".into(),
            to: "verifier".into(),
            signed: "[from: supervisor] no-leader-expire".into(),
            now: Some(1_700_000_000_000),
            ttl_ms: Some(10),
            ..Default::default()
        },
    )
    .unwrap();
    let (exp_n, notif_n, alarm_n) = expire_and_notify(nl_root, Some(1_700_000_001_000)).unwrap();
    assert_eq!((exp_n, notif_n, alarm_n), (1, 0, 0));
    assert_eq!(
        read_mail(nl_root, "verifier", &nl_letter.id).unwrap()["state"],
        "dead"
    );

    // 5. Admin actions clear holdReason/holdSince/escalatedAt + write log lines;
    //    INDEX.md, .letter-state.json, and fallback.log content assertions.
    let held_m = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "verifier".into(),
            signed: "[from: leader] admin-clear-check".into(),
            now: Some(1_700_000_060_000),
            ..Default::default()
        },
    )
    .unwrap();
    let mut hold_extra = Map::new();
    hold_extra.insert("escalatedAt".into(), Value::from(1_700_000_060_050i64));
    let _ = apply_hold(
        root,
        "verifier",
        &held_m.id,
        "manual_clear",
        Some(1_700_000_060_010),
        hold_extra,
    )
    .unwrap();
    let ret_res = retry_mail(root, "verifier", &held_m.id, Some(&human), None).unwrap();
    assert!(ret_res.ok);
    let after_ret = read_mail(root, "verifier", &held_m.id).unwrap();
    assert!(after_ret["holdReason"].is_null());
    assert!(after_ret["holdSince"].is_null());
    assert!(after_ret["escalatedAt"].is_null());
    let rec_res = recall_mail(root, "verifier", &held_m.id, Some(&human)).unwrap();
    assert!(rec_res.ok);
    let after_rec = read_mail(root, "verifier", &held_m.id).unwrap();
    assert_eq!(after_rec["state"], "dead");
    assert!(after_rec["holdReason"].is_null());
    let req_res = requeue_mail(root, "verifier", &held_m.id, Some(&human), None, None).unwrap();
    assert!(req_res.ok);
    let after_req = read_mail(root, "verifier", &held_m.id).unwrap();
    assert_eq!(after_req["state"], "queued");
    assert!(after_req["deadReason"].is_null());
    assert!(after_req["holdReason"].is_null());

    let ver_logs = read_mail_log_entries(root, "verifier");
    assert!(ver_logs.iter().any(|e| e.id == held_m.id && e.event == "queued" && e.reason == "retry"));
    assert!(ver_logs.iter().any(|e| e.id == held_m.id && e.event == "recalled"));
    assert!(ver_logs.iter().any(|e| e.id == held_m.id && e.event == "queued" && e.reason == "requeue"));

    let index_md = fs::read_to_string(root.join("work/mail/verifier/log/INDEX.md")).unwrap();
    assert!(index_md.contains("# 邮局日志索引（verifier）"));
    assert!(index_md.contains("| 000001-000500.log |"));
    let state_json: Value = serde_json::from_str(
        &fs::read_to_string(root.join("work/mail/verifier/log/.letter-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state_json["v"], 1);
    assert!(state_json["seq"].as_u64().unwrap_or(0) >= 4);

    let trail = with_channel_attempt(&after_ret, "codex-app-server", false, "timeout");
    assert!(append_fallback_log(root, "leader", "verifier", &held_m.id, &trail, true).unwrap());
    let fb_log = fs::read_to_string(root.join("work/mail/fallback.log")).unwrap();
    let fb_line = fb_log
        .lines()
        .find(|l| l.contains(&held_m.id))
        .expect("fallback.log must contain letter id");
    let fb_cols: Vec<&str> = fb_line.split('\t').collect();
    assert_eq!(fb_cols.len(), 5);
    assert_eq!(fb_cols[1], "leader");
    assert_eq!(fb_cols[2], "verifier");
    assert_eq!(fb_cols[3], held_m.id);
    assert!(fb_cols[4].contains("codex-app-server 失败(timeout) → 投递失败"));

    // 6. TEST_GUARD_BLOCKED preserves code & exit_code 3 on registered project root when CODINGHUB_TEST=1.
    let tg_dir = TempDir::new().unwrap();
    let protected_root = tg_dir.path().join("registered-project");
    fs::create_dir_all(&protected_root).unwrap();
    let fake_registry = tg_dir.path().join("projects.json");
    fs::write(
        &fake_registry,
        json!({ "projects": [{ "dir": protected_root.to_string_lossy() }] }).to_string(),
    )
    .unwrap();
    // SAFETY: test only registers a fresh TempDir path; other tests use distinct TempDirs.
    unsafe {
        std::env::set_var("CODINGHUB_TEST", "1");
        std::env::set_var("CODINGHUB_TEST_REAL_REGISTRY", &fake_registry);
    }
    let tg_enq = enqueue_mail(
        &protected_root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            signed: "[from: leader] blocked".into(),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(tg_enq.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_enq.exit_code, 3);

    let tg_lock = with_log_lock(
        &protected_root.join("work/mail/supervisor/log/.mail-log.lock"),
        100,
        1000,
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(tg_lock.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_lock.exit_code, 3);

    let tg_idx = rebuild_mail_log_index(&protected_root, "supervisor").unwrap_err();
    assert_eq!(tg_idx.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_idx.exit_code, 3);

    let tg_fb =
        append_fallback_log(&protected_root, "a", "b", &held_m.id, &trail, true).unwrap_err();
    assert_eq!(tg_fb.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_fb.exit_code, 3);

    let tg_stash = delete_stashes_for_mail(&protected_root, "supervisor", &held_m.id).unwrap_err();
    assert_eq!(tg_stash.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_stash.exit_code, 3);

    let tg_rot = release_rotate_overlimit_hold(&protected_root, "supervisor", false).unwrap_err();
    assert_eq!(tg_rot.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_rot.exit_code, 3);

    let tg_mig = migrate_legacy_handoffs(&protected_root, "supervisor").unwrap_err();
    assert_eq!(tg_mig.code, codes::TEST_GUARD_BLOCKED);
    assert_eq!(tg_mig.exit_code, 3);

    unsafe {
        std::env::remove_var("CODINGHUB_TEST_REAL_REGISTRY");
    }

    // Ensure sup is still valid to avoid unused variable warning.
    assert_eq!(sup.seat.as_deref(), Some("supervisor"));
}

#[tokio::test]
async fn i508_i536_structured_send_file_allow_and_reject() {
    let dir = setup_project("M");
    let root = dir.path();
    fs::rename(root.join("work/stages/001-demo"), root.join("work/stages/001-old")).unwrap();
    fs::create_dir_all(root.join("work/stages/002-active")).unwrap();
    fs::write(root.join("work/coordination/C100-reply2.md"), "# C100 reply2\nok\n").unwrap();
    fs::write(root.join("work/coordination/C101-q.md"), "# C101 q\ncheck\n").unwrap();
    fs::write(root.join("work/coordination/C102-resp.md"), "# C102 resp\ndone\n").unwrap();
    fs::write(root.join("work/stages/002-active/note.md"), "# Active note\nprogress\n").unwrap();
    fs::write(root.join("work/stages/001-old/note.md"), "# Old\nold\n").unwrap();
    fs::write(root.join("work/coordination/empty.md"), "").unwrap();
    fs::write(root.join("work/coordination/ws.md"), "   \n\t  \n").unwrap();
    fs::write(root.join("work/coordination/C103-ask.md"), "# Ask\nbody\n").unwrap();
    fs::write(root.join("outside.md"), "outside").unwrap();
    let lead = caller_seat("leader", "leader", "t-lead", root);
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);

    // reply with --file -> succeeds, signed points to actual file (NOT C100-reply.md)
    let r = send_mail_core(root, &SendMailParams { to: "supervisor".into(), msg_type: Some("reply".into()), id: Some("C100".into()), file: Some("work/coordination/C100-reply2.md".into()), idempotency_key: Some("k-i508".into()), ..Default::default() }, Some(&lead), None).await.unwrap();
    let signed = read_mail(root, "supervisor", &r.mail_id).unwrap()["signed"].as_str().unwrap().to_string();
    assert!(signed.contains("见 work/coordination/C100-reply2.md") && !signed.contains("C100-reply.md"), "{signed}");

    // idempotency includes file: same key + same id + different file -> IDEMPOTENCY_CONFLICT
    let conflict = send_mail_core(root, &SendMailParams { to: "supervisor".into(), msg_type: Some("reply".into()), id: Some("C100".into()), file: Some("work/coordination/C101-q.md".into()), idempotency_key: Some("k-i508".into()), ..Default::default() }, Some(&lead), None).await.unwrap_err();
    assert_eq!(conflict.code, codes::IDEMPOTENCY_CONFLICT);

    // query, response, notify (active stage + subdir cwd fallback) -> succeed & point to actual file
    let mut sup_sub = sup.clone();
    sup_sub.cwd = root.join("work/coordination");
    for (who, to, ty, cid, file) in [
        (&lead, "supervisor", "query", "C101", "work/coordination/C101-q.md"),
        (&sup, "leader", "response", "C102", "work/coordination/C102-resp.md"),
        (&sup_sub, "leader", "notify", "C103", "work/stages/002-active/note.md"),
    ] {
        let sent = send_mail_core(root, &SendMailParams { to: to.into(), msg_type: Some(ty.into()), id: Some(cid.into()), file: Some(file.into()), ..Default::default() }, Some(who), None).await.unwrap();
        let s = read_mail(root, to, &sent.mail_id).unwrap()["signed"].as_str().unwrap().to_string();
        assert!(s.contains(&format!("见 {file}")), "{ty}: {s}");
    }

    // Reject out-of-bounds, inactive stage, empty, whitespace-only, and unsupported type (ask --file)
    let mut lead_work = lead.clone();
    lead_work.cwd = root.join("work");
    for (who, to, ty, cid, file) in [
        (&lead_work, "supervisor", "reply", "C100", "../outside.md"),
        (&lead, "supervisor", "reply", "C100", "work/stages/001-old/note.md"),
        (&lead, "supervisor", "reply", "C100", "work/coordination/empty.md"),
        (&lead, "supervisor", "reply", "C100", "work/coordination/ws.md"),
        (&sup, "leader", "ask", "C103", "work/coordination/C103-ask.md"),
    ] {
        let err = send_mail_core(root, &SendMailParams { to: to.into(), msg_type: Some(ty.into()), id: Some(cid.into()), file: Some(file.into()), ..Default::default() }, Some(who), None).await.unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS, "{ty} {file}: {err:?}");
    }
}

#[tokio::test]
async fn i342_peer_notify_cc_leader_and_reject_dispatch() {
    let dir = setup_project("M");
    let root = dir.path();
    fs::write(root.join("work/coordination/C010-notify.md"), "# C010\npeer sync\n").unwrap();
    fs::write(root.join("work/coordination/C011-note.md"), "# C011\ncustom note\n").unwrap();
    let sup = caller_seat("supervisor", "supervisor", "t-sup", root);
    // 1. Peer notify + auto-CC leader + idempotent retry (no duplicate CC)
    let p1 = SendMailParams { to: "supervisor2".into(), msg_type: Some("notify".into()), id: Some("C010".into()), idempotency_key: Some("i342-idem".into()), ..Default::default() };
    let r1 = send_mail_core(root, &p1, Some(&sup), None).await.unwrap();
    assert!(r1.output.contains("已自动抄送 leader"), "{}", r1.output);
    let cc1_id = r1.cc_mail_id.clone().expect("cc_mail_id");
    assert!(send_mail_core(root, &p1, Some(&sup), None).await.unwrap().replayed);
    assert_eq!((list_queue(root, "supervisor2").len(), list_queue(root, "leader").len()), (1, 1));
    assert!(read_mail(root, "supervisor2", &r1.mail_id).unwrap()["signed"].as_str().unwrap().contains("work/coordination/C010-notify.md"));
    let cc1 = read_mail(root, "leader", &cc1_id).unwrap();
    assert_eq!(cc1["from"].as_str(), Some("supervisor"));
    assert!(cc1["signed"].as_str().unwrap().contains("[CC→supervisor2]") && cc1["signed"].as_str().unwrap().contains("work/coordination/C010-notify.md"));
    // 2. Peer notify with --file points both primary and CC to custom file
    let r2 = send_mail_core(root, &SendMailParams { to: "supervisor2".into(), msg_type: Some("notify".into()), id: Some("C011".into()), file: Some("work/coordination/C011-note.md".into()), ..Default::default() }, Some(&sup), None).await.unwrap();
    assert!(read_mail(root, "supervisor2", &r2.mail_id).unwrap()["signed"].as_str().unwrap().contains("work/coordination/C011-note.md"));
    assert!(read_mail(root, "leader", r2.cc_mail_id.as_deref().unwrap()).unwrap()["signed"].as_str().unwrap().contains("work/coordination/C011-note.md"));
    // 3. Non-notify peer messages rejected with "同级只能通知"; self-notify rejected
    for ty in ["query", "stage_dispatch", "ask", "response"] {
        let e = send_mail_core(root, &SendMailParams { to: "supervisor2".into(), msg_type: Some(ty.into()), id: Some("C010".into()), stage: Some("001".into()), ..Default::default() }, Some(&sup), None).await.unwrap_err();
        assert_eq!((e.code.as_str(), e.exit_code), (codes::INVALID_PARAMS, 2), "{ty}: {e:?}");
        assert!(e.message.contains("同级只能通知"), "{ty}: {}", e.message);
    }
    assert_eq!(send_mail_core(root, &SendMailParams { to: "supervisor".into(), msg_type: Some("notify".into()), id: Some("C010".into()), ..Default::default() }, Some(&sup), None).await.unwrap_err().code, codes::INVALID_PARAMS);
    // 4. Unbound leader emits warning without failing primary send
    let roster_md = fs::read_to_string(root.join("ledger/roster.md")).unwrap().replace("| t-lead |", "| — |");
    fs::write(root.join("ledger/roster.md"), roster_md).unwrap();
    let r3 = send_mail_core(root, &SendMailParams { to: "supervisor2".into(), msg_type: Some("notify".into()), id: Some("C010".into()), ..Default::default() }, Some(&sup), None).await.unwrap();
    assert!(r3.cc_mail_id.is_none() && r3.warnings.iter().any(|w| w.contains("leader")));
}

#[tokio::test]
async fn i539_send_mail_core_rejects_kimi_formal_seat() {
    let dir = setup_project("M");
    let root = dir.path();
    let mut roster_md = fs::read_to_string(root.join("ledger/roster.md")).unwrap();
    roster_md = roster_md.replace("| verifier | verifier | pi | t-ver | — | active |", "| verifier | verifier | pi | t-ver | — | active |\n| dev-k | supervisor | kimi | t-kimi | — | active |");
    fs::write(root.join("ledger/roster.md"), roster_md).unwrap();
    let leader = caller_seat("leader", "leader", "t-lead", root);
    let err = send_mail_core(root, &SendMailParams { to: "dev-k".into(), msg_type: Some("stage_dispatch".into()), stage: Some("001".into()), ..Default::default() }, Some(&leader), None).await.unwrap_err();
    assert_eq!((err.code.as_str(), err.exit_code), (codes::INVALID_PARAMS, 2), "{err:?}");
    assert!(err.message.contains("D-141") && err.message.contains("kimi"), "{}", err.message);
    assert!(list_queue(root, "dev-k").is_empty());
}
