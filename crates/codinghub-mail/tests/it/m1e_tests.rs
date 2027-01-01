//! `m1e` integration tests for `constants.rs`, `steps/confirm.rs`,
//! `steps/dispatch.rs`, `steps/identity.rs`, `flow.rs`, and `courier.rs`.

use codinghub_mail::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, HcHook, MailChannel, PayloadKind,
};
use codinghub_mail::config::EngineMailConfig;
use codinghub_mail::constants::{
    append_verify_log, append_watchdog_event, idle_probe_timeout_ms, mark_letters_notified,
    next_notification_id, notification_marker, notify_repeat_ms, record_notify_trail,
    sanitize_reason_code, stuck_timings, HC_CIRCUIT_COOLDOWN_MS, MarkNotifiedOpts,
    VerifyLogEntry,
};
use codinghub_mail::flow::{
    build_courier_ctx, deliver_system_now, manual_send, probe_recipient_idle, recover_in_flight,
    reset_housekeeping_throttle, resolve_engine_retry_ms, run_courier_tick, CourierCtxOpts,
    DeliverSystemNowOpts,
};
use codinghub_mail::hc::HcResult;
use codinghub_mail::mail::{enqueue_mail, read_mail, transition_mail, EnqueueMailRequest};
use codinghub_mail::pty_lock::PasteOutcome;
use codinghub_mail::steps::confirm::{
    advance_stuck_letters, attempt_due, build_mail_stuck_osc_payload, compose_notify_text,
    finalize_mail_stuck_osc_write, notification_window, notification_window_needs_idle,
    read_stuck_ledger, shell_single_quote, NotificationLane, NotificationWindowOpts,
    OscWriteRequest, ReminderOutcome,
};
use codinghub_mail::steps::dispatch::{
    assemble_channel_steps, deliver_with_unified_lock, dispatch_payload_via_channels,
    engine_requires_gate_screen, merge_channel_params, resolve_engine_mail_channels,
    resolve_raw_command_fallback_channels, rotating_state_safe, run_unified_delivery_rounds,
    AttemptOutcome, RegisteredChannel, UnifiedLockHooks, UnifiedRoundsOpts,
};
use codinghub_mail::steps::identity::{
    check_gate, check_herdr_agent_identity, get_terminal_circuit_state,
    is_authoritative_mail_seat_state, is_confirmed_idle_status, is_terminal_circuit_open,
    mail_core_state_mode, read_watchdog_anomaly, reset_terminal_circuit_breakers, run_hc_async,
    safe_get_async, CheckGateOpts, CoreSeatState, IdentityCtx, TerminalBreakerStore,
};
use codinghub_project::roster::RosterMember;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn map_from(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn setup_mail_project() -> TempDir {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("ledger")).unwrap();
    fs::write(
        tmp.path().join("ledger").join("roster.md"),
        concat!(
            "# 名册\n\n",
            "## 成员\n\n",
            "| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n",
            "|---|---|---|---|---|---|---|---|---|---|\n",
            "| leader | leader | claude | t0 |  |  |  | local | active |  |\n",
            "| supervisor | supervisor | claude | t1 |  |  |  | local | active |  |\n",
        ),
    )
    .unwrap();
    tmp
}

fn enqueue_one(root: &std::path::Path, to: &str, now_ms: i64) -> String {
    let res = enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: to.into(),
            msg_type: Some("task".into()),
            signed: format!("[from: leader] hello at {now_ms}"),
            now: Some(now_ms),
            ..Default::default()
        },
    )
    .unwrap();
    res.id
}

#[derive(Clone)]
struct MockChannel {
    name: &'static str,
    needs: &'static [&'static str],
    probe_ok: bool,
    probe_reason: &'static str,
    deliver_mode: &'static str, // "queued" | "rejected" | "unknown"
    deliver_reason: &'static str,
    idle_val: Option<bool>,
    seen_params: Arc<Mutex<Vec<Map<String, Value>>>>,
    calls: Arc<AtomicUsize>,
}

impl MockChannel {
    fn new(
        name: &'static str,
        needs: &'static [&'static str],
        probe_ok: bool,
        deliver_mode: &'static str,
        deliver_reason: &'static str,
    ) -> Self {
        Self {
            name,
            needs,
            probe_ok,
            probe_reason: "probe_nope",
            deliver_mode,
            deliver_reason,
            idle_val: None,
            seen_params: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl MailChannel for MockChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: self.name,
            needs: self.needs,
        }
    }

    fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
        if self.probe_ok {
            ChannelProbe::available()
        } else {
            ChannelProbe::unavailable(self.probe_reason)
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_params.lock().unwrap().push(ctx.params.clone());
        match self.deliver_mode {
            "queued" => ChannelOutcome::delivered(self.name, Some(json!({ "ok": true }))),
            "unknown" => ChannelOutcome::uncertain(self.name, self.deliver_reason),
            _ => ChannelOutcome::failed(self.name, self.deliver_reason),
        }
    }

    fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
        self.idle_val
    }
}

fn live_claude_hc_json(term: &str, state: &str) -> String {
    json!({
        "name": term,
        "address": term,
        "state": "live",
        "agent": "claude",
        "status": { "state": state, "app": "claude" },
        "labels": {}
    })
    .to_string()
}

// ============================================================================
// 1. constants.rs
// ============================================================================

#[test]
fn m1e_constants_timings_markers_and_logs() {
    let mut env = BTreeMap::new();
    assert_eq!(notify_repeat_ms(&env), 600_000);
    assert_eq!(idle_probe_timeout_ms(&env, Some(1500)), 1500);
    env.insert("MAIL_ESCALATE_MS".into(), "90000".into());
    env.insert("MAIL_STUCK_DEAD_MS".into(), "60000".into());
    let st = stuck_timings(&env);
    assert_eq!(st.escalate_ms, 60_000);
    assert_eq!(st.unhandled_ms, 60_000);

    assert_eq!(sanitize_reason_code("  Foo-Bar! Baz  "), "foo_bar_baz");
    assert_eq!(sanitize_reason_code("!!!"), "error");

    let nid1 = next_notification_id(Some(1_700_000_000_000));
    let nid2 = next_notification_id(Some(1_700_000_000_000));
    assert!(nid1.starts_with("n1700000000000-"));
    assert_ne!(nid1, nid2);
    assert_eq!(notification_marker(&nid1), format!("〔通知 {nid1}〕"));

    let tmp = setup_mail_project();
    assert!(append_watchdog_event(tmp.path(), "mail_stuck", "a|b\nc"));
    let wd = fs::read_to_string(tmp.path().join("work/status/watchdog.md")).unwrap();
    assert!(wd.contains("mail_stuck") && wd.contains("a｜b c"));

    assert!(append_verify_log(
        tmp.path(),
        "supervisor",
        &VerifyLogEntry {
            term: Some("t1"),
            engine: Some("claude"),
            reason: Some("mismatch"),
            ..Default::default()
        }
    ));
    let vlog =
        fs::read_to_string(tmp.path().join("work/runtime/mail-verify/supervisor.log")).unwrap();
    assert!(vlog.contains("\"reason\":\"mismatch\""));
}

// ============================================================================
// 2. steps/confirm.rs
// ============================================================================

#[test]
fn m1e_confirm_compose_notify_text_and_window_three_states() {
    let tmp = setup_mail_project();
    assert_eq!(compose_notify_text(0, "n1", None, Some(tmp.path())), None);
    let txt = compose_notify_text(2, "n1", None, Some(tmp.path())).unwrap();
    assert!(txt.contains("codinghub mail read") && txt.contains("〔通知 n1〕"));
    fs::create_dir_all(tmp.path().join("scripts")).unwrap();
    let legacy_mail = tmp.path().join("scripts/mail.mjs");
    fs::write(&legacy_mail, "// legacy\n").unwrap();
    for explicit in [None, Some(legacy_mail.as_path())] {
        let t = compose_notify_text(2, "n1", explicit, Some(tmp.path())).unwrap();
        assert!(t.contains("codinghub mail read") && !t.contains("mail.mjs"), "{t}");
    }
    assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");

    const T0: i64 = 1_700_000_000_000;
    let id1 = enqueue_one(tmp.path(), "supervisor", T0);
    let env = BTreeMap::new();
    let opts_idle = NotificationWindowOpts {
        idle: Some(true),
        mail_spec_remind_ms: Some(120_000),
        mail_spec_remind_max: Some(2),
    };
    assert!(notification_window(tmp.path(), "supervisor", T0, &env, None, &opts_idle).open);

    let letter1 = read_mail(tmp.path(), "supervisor", &id1).unwrap();
    mark_letters_notified(
        tmp.path(),
        "supervisor",
        std::slice::from_ref(&letter1),
        &MarkNotifiedOpts {
            notification_id: "n-1",
            now_ms: T0,
            via: "claude-socket",
            term: "t1",
            engine: "claude",
            queued: false,
            log_reason: None,
        },
    );
    record_notify_trail(tmp.path(), "supervisor", &[letter1], "claude-socket");

    let opts_busy = NotificationWindowOpts {
        idle: Some(false),
        mail_spec_remind_ms: Some(120_000),
        mail_spec_remind_max: Some(2),
    };
    assert!(
        !notification_window(tmp.path(), "supervisor", T0 + 150_000, &env, None, &opts_busy).open
    );
    assert!(
        !notification_window(tmp.path(), "supervisor", T0 + 50_000, &env, None, &opts_idle).open
    );
    assert!(
        notification_window(tmp.path(), "supervisor", T0 + 600_000, &env, None, &opts_idle).open
    );
    assert!(notification_window_needs_idle(
        tmp.path(),
        "supervisor",
        T0 + 600_000,
        &env,
        Some(&NotificationLane::Untargeted),
        &opts_idle,
    ));

    assert!(
        !notification_window(tmp.path(), "supervisor", T0 + 5_400_000, &env, None, &opts_idle)
            .open
    );
    let _id2 = enqueue_one(tmp.path(), "supervisor", T0 + 5_400_000);
    assert!(
        notification_window(tmp.path(), "supervisor", T0 + 5_400_000, &env, None, &opts_idle).open
    );
    let opts_none = NotificationWindowOpts {
        idle: None,
        mail_spec_remind_ms: Some(120_000),
        mail_spec_remind_max: Some(2),
    };
    assert!(
        !notification_window(tmp.path(), "supervisor", T0 + 5_400_000, &env, None, &opts_none)
            .open
    );
}

#[test]
fn m1e_confirm_osc_and_stuck_state_machine() {
    let payload = build_mail_stuck_osc_payload("codinghub/mail-stuck", "hi", "question");
    assert!(payload.contains("id=codinghub/mail-stuck"));
    assert!(payload.contains(":kind=question:msg="));

    let tmp = setup_mail_project();
    let bad_pid = finalize_mail_stuck_osc_write::<fn(u32, &str) -> Result<(), String>>(
        &OscWriteRequest {
            state: Some("live"),
            fg_pid: Some(1),
            has_error: false,
            id: "codinghub/mail-stuck",
            msg: "test",
            kind: "question",
            proc_root: tmp.path(),
        },
        None,
    );
    assert!(!bad_pid.ok && bad_pid.reason.as_deref() == Some("invalid_pid"));

    let mut written = Vec::<(u32, String)>::new();
    let ok_osc = finalize_mail_stuck_osc_write(
        &OscWriteRequest {
            state: Some("live"),
            fg_pid: Some(4242),
            has_error: false,
            id: "codinghub/mail-stuck",
            msg: "stuck",
            kind: "question",
            proc_root: tmp.path(),
        },
        Some(|pid: u32, data: &str| {
            written.push((pid, data.to_string()));
            Ok(())
        }),
    );
    assert!(ok_osc.ok && written.len() == 1 && written[0].0 == 4242);

    const T0: i64 = 1_700_000_000_000;
    let id = enqueue_one(tmp.path(), "supervisor", T0);
    let mut patch = Map::new();
    patch.insert("holdReason".into(), json!("no_input_box"));
    patch.insert("holdSince".into(), json!(T0));
    transition_mail(tmp.path(), "supervisor", &id, patch, None).unwrap();

    let timings = codinghub_mail::constants::StuckTimings {
        retry_ms: 30_000,
        escalate_ms: 10_000,
        unhandled_ms: 20_000,
    };
    let mut reminded_calls = 0usize;
    let out1 = advance_stuck_letters(tmp.path(), T0 + 14_000, timings, |_req| {
        reminded_calls += 1;
        ReminderOutcome {
            ok: true,
            via: "leader".into(),
            term: None,
            osc: None,
            osc_reason: None,
        }
    });
    assert_eq!(out1.escalated.len(), 1);
    assert_eq!(out1.dead.len(), 0);
    assert_eq!(reminded_calls, 1);

    let out1b = advance_stuck_letters(tmp.path(), T0 + 15_000, timings, |_| {
        reminded_calls += 1;
        ReminderOutcome {
            ok: true,
            via: "leader".into(),
            term: None,
            osc: None,
            osc_reason: None,
        }
    });
    assert_eq!(out1b.reminded.len(), 0);
    assert_eq!(reminded_calls, 1);

    let out2 = advance_stuck_letters(tmp.path(), T0 + 24_000, timings, |_| {
        reminded_calls += 1;
        ReminderOutcome {
            ok: true,
            via: "leader".into(),
            term: None,
            osc: None,
            osc_reason: None,
        }
    });
    assert_eq!(out2.dead.len(), 1);
    assert_eq!(read_stuck_ledger(tmp.path()).reminders.len(), 2);
    let dead_rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
    assert_eq!(dead_rec["state"], "dead");
    assert_eq!(dead_rec["deadReason"], "unhandled");
    assert!(attempt_due(&json!({}), 50_000, 30_000));
    assert!(!attempt_due(
        &json!({ "lastNotifyAttemptAt": 40_000 }),
        50_000,
        30_000
    ));
}

// ============================================================================
// 3. steps/dispatch.rs (C1430 Erratum 22 + C1432 #3)
// ============================================================================

#[test]
fn m1e_dispatch_channel_order_skip_rules_and_param_merge() {
    let ch1 = Arc::new(MockChannel::new("ch-a", &[], true, "queued", ""));
    let ch2 = Arc::new(MockChannel::new(
        "ch-b",
        &["screen", "slashProbe"],
        true,
        "queued",
        "",
    ));
    let ch3 = Arc::new(MockChannel::new("ch-c", &["screen"], true, "queued", ""));

    let mut registry = BTreeMap::new();
    registry.insert(
        "ch-a".into(),
        RegisteredChannel {
            channel: ch1,
            default_params: map_from(json!({ "ackTimeoutMs": 5000, "keepDefault": true })),
            spool_cleaner: None,
        },
    );
    registry.insert(
        "ch-b".into(),
        RegisteredChannel {
            channel: ch2,
            default_params: map_from(json!({ "ackTimeoutMs": 4000 })),
            spool_cleaner: None,
        },
    );
    registry.insert(
        "ch-c".into(),
        RegisteredChannel {
            channel: ch3,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );

    let mut cfg = EngineMailConfig {
        channels: vec![
            "ch-disabled".into(),
            "ch-nosupport".into(),
            "ch-a".into(),
            "ch-a".into(),
            "ch-b".into(),
        ],
        slash_probe: false,
        ..Default::default()
    };
    cfg.channel
        .insert("ch-disabled".into(), map_from(json!({ "enabled": false })));
    cfg.channel
        .insert("ch-nosupport".into(), map_from(json!({ "support": "no" })));
    cfg.channel
        .insert("ch-a".into(), map_from(json!({ "ackTimeoutMs": 1200 })));
    cfg.channel.insert(
        "ch-c".into(),
        map_from(json!({ "support": "no", "ackTimeoutMs": 7777 })),
    );

    let resolved = resolve_engine_mail_channels(&cfg, &registry);
    let names: Vec<&str> = resolved.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["ch-a", "ch-b"]);
    assert_eq!(resolved[0].params["ackTimeoutMs"], 1200);
    assert_eq!(resolved[0].params["keepDefault"], true);
    assert!(!engine_requires_gate_screen(&cfg, &registry));

    let fb = resolve_raw_command_fallback_channels(
        &["ch-c".into(), "ch-disabled".into()],
        &cfg,
        &registry,
    );
    assert_eq!(fb.len(), 1);
    assert_eq!(fb[0].name, "ch-c");
    assert_eq!(fb[0].params["ackTimeoutMs"], 7777);

    let steps_a = assemble_channel_steps(resolved[0].meta.as_ref(), "raw-command", false);
    assert!(!steps_a.allowed);
    let steps_b_no_slash =
        assemble_channel_steps(resolved[1].meta.as_ref(), "raw-command", false);
    assert!(steps_b_no_slash.allowed);
    assert_eq!(steps_b_no_slash.steps, vec!["screen"]);
    let steps_b_slash = assemble_channel_steps(resolved[1].meta.as_ref(), "mail-notify", true);
    assert_eq!(steps_b_slash.steps, vec!["screen", "slashProbe"]);

    let merged = merge_channel_params(
        &map_from(json!({ "a": 1, "b": 2 })),
        Some(&map_from(json!({ "b": 9 }))),
    );
    assert_eq!(merged["a"], 1);
    assert_eq!(merged["b"], 9);
}

#[test]
fn m1e_dispatch_c1430_no_ack_timeout_switches_channel_and_cleans_sibling_spools() {
    let ch1 = Arc::new(MockChannel::new(
        "stop-hook",
        &[],
        true,
        "unknown",
        "ack_timeout",
    ));
    let ch2 = Arc::new(MockChannel::new("pty", &["screen"], true, "queued", ""));
    let cleaned_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let cleaned_clone = Arc::clone(&cleaned_ids);

    let mut registry = BTreeMap::new();
    registry.insert(
        "stop-hook".into(),
        RegisteredChannel {
            channel: ch1,
            default_params: map_from(json!({ "ackTimeoutMs": 150 })),
            spool_cleaner: Some(Arc::new(move |_ctx, id, _params| {
                cleaned_clone.lock().unwrap().push(id.to_string());
                true
            })),
        },
    );
    registry.insert(
        "pty".into(),
        RegisteredChannel {
            channel: ch2,
            default_params: map_from(json!({ "ackTimeoutMs": 200 })),
            spool_cleaner: None,
        },
    );

    let cfg = EngineMailConfig {
        channels: vec!["stop-hook".into(), "pty".into()],
        ..Default::default()
    };
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify");
    ctx.seat = Some("supervisor".into());
    ctx.mail_ids = vec!["M1".into()];
    ctx.notification_id = Some("N1".into());

    let mut locks = 0usize;
    let mut unlocks = 0usize;
    let mut waited_for: Vec<(String, u64)> = Vec::new();

    let mut lock_fn = || {
        locks += 1;
        Ok(())
    };
    let mut unlock_fn = || {
        unlocks += 1;
        Ok(())
    };
    let mut wait_fn = |ch_name: &str, timeout_ms: u64| -> Option<Value> {
        waited_for.push((ch_name.to_string(), timeout_ms));
        None
    };
    let mut hooks = UnifiedLockHooks {
        lock: &mut lock_fn,
        unlock: &mut unlock_fn,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: Some(&mut wait_fn),
        sleep_fn: None,
    };

    let res = deliver_with_unified_lock(&ctx, &cfg, &registry, &[], &mut hooks);
    assert_eq!(res.outcome, "queued");
    assert_eq!(res.channel.as_deref(), Some("pty"));
    assert_eq!(res.lock_count, 1);
    assert_eq!(locks, 1);
    assert_eq!(unlocks, 1);
    assert_eq!(waited_for.len(), 1);
    assert_eq!(waited_for[0].0, "stop-hook");
    assert!(
        waited_for[0].1 <= 150 && waited_for[0].1 >= 50,
        "remaining ack timeout should be within tolerance of 150ms, got {}",
        waited_for[0].1
    );
    assert_eq!(res.attempts.len(), 2);
    assert_eq!(res.attempts[0].outcome, AttemptOutcome::Unknown);
    assert_eq!(res.attempts[1].outcome, AttemptOutcome::Queued);
    let cleanup = res.spool_cleanup.unwrap();
    assert_eq!(cleanup.channels, vec!["stop-hook".to_string()]);
    assert_eq!(cleanup.removed, 2);
    assert_eq!(
        *cleaned_ids.lock().unwrap(),
        vec!["M1".to_string(), "N1".to_string()]
    );
}

#[test]
fn m1e_dispatch_round_retry_and_escalation() {
    const T0: i64 = 1_700_000_000_000;
    let tmp = setup_mail_project();
    let id = enqueue_one(tmp.path(), "supervisor", T0);

    let ch_fail = Arc::new(MockChannel::new("ch-fail", &[], true, "rejected", "busy"));
    let mut registry = BTreeMap::new();
    registry.insert(
        "ch-fail".into(),
        RegisteredChannel {
            channel: ch_fail,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let cfg = EngineMailConfig {
        channels: vec!["ch-fail".into()],
        retry_wait_ms: 50,
        max_fail_rounds: 3,
        ..Default::default()
    };
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify");
    ctx.seat = Some("supervisor".into());
    ctx.mail_ids = vec![id.clone()];

    let mut sleeps = Vec::<u64>::new();
    let mut sleep_fn = |ms: u64| sleeps.push(ms);
    let mut noop_lock = || Ok(());
    let mut noop_unlock = || Ok(());
    let mut hooks = UnifiedLockHooks {
        lock: &mut noop_lock,
        unlock: &mut noop_unlock,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: Some(&mut sleep_fn),
    };

    let res = run_unified_delivery_rounds(
        &ctx,
        &cfg,
        &registry,
        &UnifiedRoundsOpts {
            root: Some(tmp.path()),
            role: "supervisor",
            raw_command_channels: &[],
            single_round: false,
            now_ms: Some(20_000),
        },
        &mut hooks,
    );
    assert_eq!(res.outcome, "escalated");
    assert!(res.escalated);
    assert_eq!(res.rounds, 3);
    assert_eq!(res.lock_count, 3);
    assert_eq!(sleeps, vec![50, 50]);

    let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
    assert_eq!(rec["state"], "escalated");
    assert_eq!(rec["holdReason"], "busy");
    assert_eq!(rec["escalatedAt"], 20_000);

    let mut noop_lock2 = || Ok(());
    let mut noop_unlock2 = || Ok(());
    let mut compat_hooks = UnifiedLockHooks {
        lock: &mut noop_lock2,
        unlock: &mut noop_unlock2,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: None,
    };
    let compat = dispatch_payload_via_channels(&ctx, &cfg, &registry, &[], &mut compat_hooks);
    assert_eq!(compat.outcome, "rejected");
}

// ============================================================================
// 4. steps/identity.rs (Circuit breaker, I-191, watchdog, core state, D2 gate)
// ============================================================================

#[test]
fn m1e_identity_circuit_breaker_lifecycle_and_i191_gate() {
    let tmp = setup_mail_project();
    reset_terminal_circuit_breakers(Some(tmp.path()));

    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let clock_clone = Arc::clone(&clock);
    let breaker = Arc::new(Mutex::new(TerminalBreakerStore::default()));
    let fail_reads = Arc::new(AtomicUsize::new(2));
    let fail_clone = Arc::clone(&fail_reads);

    let ctx = IdentityCtx {
        root: Some(tmp.path().to_path_buf()),
        breaker: Some(Arc::clone(&breaker)),
        now: Some(Arc::new(move || clock_clone.load(Ordering::SeqCst))),
        hc: Some(Arc::new(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "read" {
                let rem = fail_clone.load(Ordering::SeqCst);
                if rem > 0 {
                    fail_clone.fetch_sub(1, Ordering::SeqCst);
                    return HcResult {
                        status: 124,
                        out: String::new(),
                        err: "hc_timeout".into(),
                        error: Some("hc_timeout".into()),
                    };
                }
                return HcResult {
                    status: 0,
                    out: "ready screen".into(),
                    err: String::new(),
                    error: None,
                };
            }
            HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "idle"),
                err: String::new(),
                error: None,
            }
        })),
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: None,
        get_seat_state: Arc::new(|_| None),
        rotating_state_safe: Arc::new(rotating_state_safe),
        is_member_paused: Arc::new(|_, _| false),
        read_screen_pair: Arc::new(|_, _, _| codinghub_mail::steps::screen::ScreenPair {
            error: None,
            plain: String::new(),
            ansi: None,
            rec: codinghub_mail::steps::screen::ScreenRec {
                state: "ready".into(),
                draft_text: String::new(),
                typed: false,
                mode: "plain".into(),
            },
            why: None,
        }),
        env: HashMap::new(),
    };

    // Two read timeouts trip the circuit breaker on t1.
    let r1 = run_hc_async(&ctx, &["read".into(), "t1".into()], 2000);
    assert!(r1.timed_out && !is_terminal_circuit_open(&ctx, "t1"));
    let r2 = run_hc_async(&ctx, &["read".into(), "t1".into()], 2000);
    assert!(r2.timed_out && is_terminal_circuit_open(&ctx, "t1"));
    assert_eq!(
        get_terminal_circuit_state(&ctx, "t1").unwrap().failures,
        2
    );

    // Next call short-circuits immediately without invoking hc.
    let r3 = run_hc_async(&ctx, &["read".into(), "t1".into()], 2000);
    assert!(r3.circuit_open);

    // Advance past cooldown -> half-open -> successful read resets breaker!
    clock.fetch_add(HC_CIRCUIT_COOLDOWN_MS as i64 + 1, Ordering::SeqCst);
    assert!(!is_terminal_circuit_open(&ctx, "t1"));
    let r4 = run_hc_async(&ctx, &["read".into(), "t1".into()], 2000);
    assert!(!r4.circuit_open && r4.result.is_ok());
    assert_eq!(
        get_terminal_circuit_state(&ctx, "t1").unwrap().failures,
        0
    );

    // I-191 agent identity check & confirmed idle status.
    let g = safe_get_async(&ctx, "t1");
    let term = g.as_ok().unwrap();
    assert!(is_confirmed_idle_status(Some(term)));
    let id_ok = check_herdr_agent_identity(Some(term), "claude");
    assert!(id_ok.ok);
    let id_mismatch = check_herdr_agent_identity(Some(term), "codex");
    assert!(!id_mismatch.ok && id_mismatch.hold.as_deref() == Some("agent_mismatch"));

    // Watchdog anomaly parsing.
    fs::create_dir_all(tmp.path().join("work/status")).unwrap();
    fs::write(
        tmp.path().join("work/status/watchdog.md"),
        "# watchdog\n<!-- machine\n{\"members\":{\"supervisor\":{\"st\":\"down\"}}}\n-->\n",
    )
    .unwrap();
    assert_eq!(read_watchdog_anomaly(tmp.path(), "supervisor"), Some("down"));

    // Core seat state mode & authority.
    let mut legacy_env = HashMap::new();
    legacy_env.insert("CODINGHUB_STATE_FOR_MAIL".into(), "legacy".into());
    assert_eq!(mail_core_state_mode(&legacy_env), "legacy");
    assert_eq!(mail_core_state_mode(&HashMap::new()), "core");
    assert!(!is_authoritative_mail_seat_state(Some(&CoreSeatState {
        state: "working".into(),
        probe_tier: Some("degraded".into()),
        terminal_live: Some(true),
        foreground_busy: Some(true),
        ..Default::default()
    })));
    assert!(is_authoritative_mail_seat_state(Some(&CoreSeatState {
        state: "working".into(),
        probe_tier: Some("primary".into()),
        terminal_live: Some(true),
        foreground_busy: Some(true),
        ..Default::default()
    })));

    // D2 check_gate: watchdog_down blocks normal letter, exempts watchdog_inquiry.
    let member = RosterMember {
        role: "supervisor".into(),
        engine: Some("claude".into()),
        hc_term: Some("t1".into()),
        ..Default::default()
    };
    let gate_normal = check_gate(
        &ctx,
        Some(&member),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&[json!({"id": "L1", "from": "leader", "type": "task"})]),
            require_screen: false,
        },
    );
    assert!(!gate_normal.pass && gate_normal.hold.as_deref() == Some("watchdog_down"));

    let gate_knock = check_gate(
        &ctx,
        Some(&member),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&[json!({"id": "L2", "from": "watchdog", "type": "watchdog_inquiry", "system": true})]),
            require_screen: false,
        },
    );
    assert!(gate_knock.pass);

    // rotating_state_safe via codinghub.lifecycle label (rotate.mjs:1084-1100).
    let mut labels = Map::new();
    labels.insert("codinghub.lifecycle".into(), json!("rotating"));
    assert_eq!(
        rotating_state_safe(tmp.path(), "supervisor", &labels).as_deref(),
        Some("rotating")
    );
}

// ============================================================================
// 5. flow.rs & courier.rs (tick, deliver_system_now, recover_in_flight, CLI)
// ============================================================================

#[test]
fn m1e_flow_tick_system_delivery_recovery_and_cli() {
    let tmp = setup_mail_project();
    reset_housekeeping_throttle(Some(tmp.path()));

    const T0: i64 = 1_700_000_000_000;
    let id1 = enqueue_one(tmp.path(), "supervisor", T0);

    let mut mock_ch = MockChannel::new("mock-fast", &[], true, "queued", "");
    mock_ch.idle_val = Some(true);
    let mock_arc = Arc::new(mock_ch);
    let mut reg = BTreeMap::new();
    reg.insert(
        "mock-fast".into(),
        RegisteredChannel {
            channel: Arc::clone(&mock_arc) as Arc<dyn MailChannel>,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );

    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()),
        hc: Some(Arc::new(|args: &[String], _ms: u64| {
            let term = args.get(1).map(String::as_str).unwrap_or("t1");
            HcResult {
                status: 0,
                out: live_claude_hc_json(term, "idle"),
                err: String::new(),
                error: None,
            }
        })),
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: None,
        breaker: None,
        paste: None,
        now: Some(Arc::new(move || T0 + 1_000)),
        sleep: None,
        mail_stuck_remind: None,
        channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_eng| {
            Some(EngineMailConfig {
                channels: vec!["mock-fast".into()],
                retry_wait_ms: 5_000,
                max_fail_rounds: 3,
                ..Default::default()
            })
        })),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    });

    assert_eq!(resolve_engine_retry_ms(&ctx, "claude"), 5_000);
    let member = RosterMember {
        role: "supervisor".into(),
        engine: Some("claude".into()),
        hc_term: Some("t1".into()),
        ..Default::default()
    };
    let idle_res = probe_recipient_idle(&ctx, &member, None, None);
    assert_eq!(idle_res.idle, Some(true));
    assert_eq!(idle_res.source, "channel");

    // Verify MailRuntimeHooks builds cleanly with real m1e callbacks.
    let hooks = ctx.runtime_hooks();
    assert!(!(hooks.circuit_open)("t1"));

    // Run courier tick -> delivers id1 via mock-fast and marks notified!
    let tick = run_courier_tick(&ctx);
    assert!(tick.skipped.is_none());
    assert_eq!(tick.roles.len(), 1);
    assert_eq!(tick.roles[0].outcome, "notified");
    assert_eq!(tick.roles[0].notified, vec![id1.clone()]);
    let rec = read_mail(tmp.path(), "supervisor", &id1).unwrap();
    assert_eq!(rec["notifiedVia"], "mock-fast");
    assert!(rec["notifiedAt"].as_i64().unwrap_or(0) > 0);

    // deliver_system_now synchronously delivers a new system letter.
    let sys_res = deliver_system_now(
        &ctx,
        "supervisor",
        "[from: watchdog] ping",
        &DeliverSystemNowOpts {
            from: "watchdog".into(),
            msg_type: Some("watchdog_inquiry".into()),
            ..Default::default()
        },
    );
    assert!(sys_res.ok && sys_res.notified);

    // recover_in_flight runs cleanly with no stale sending letters.
    let recov = recover_in_flight(&ctx);
    assert!(recov.skipped.is_none());
}

// ============================================================================
// 6. C1455 #1c: UnifiedLockHooks unlock retry once on failure
// ============================================================================

#[test]
fn m1e_dispatch_c1455_unlock_retry_once_on_failure() {
    let ch = Arc::new(MockChannel::new("ch-ok", &[], true, "queued", ""));
    let mut reg = BTreeMap::new();
    reg.insert(
        "ch-ok".into(),
        RegisteredChannel {
            channel: ch,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let cfg = EngineMailConfig {
        channels: vec!["ch-ok".into()],
        ..Default::default()
    };
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hi");
    ctx.seat = Some("supervisor".into());

    // Case 1: unlock fails once, succeeds on retry (2 calls total)
    let mut unlock_calls = 0usize;
    let mut lock_ok = || Ok(());
    let mut unlock_retry = || {
        unlock_calls += 1;
        if unlock_calls == 1 {
            Err("transient_unlock_err".into())
        } else {
            Ok(())
        }
    };
    let mut hooks = UnifiedLockHooks {
        lock: &mut lock_ok,
        unlock: &mut unlock_retry,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: None,
    };
    let res = deliver_with_unified_lock(&ctx, &cfg, &reg, &[], &mut hooks);
    assert_eq!(res.outcome, "queued");
    assert_eq!(unlock_calls, 2, "must retry unlock once on initial Err");

    // Case 2: unlock fails both times -> called exactly 2 times (never infinite loop)
    let mut unlock_calls2 = 0usize;
    let mut lock_ok2 = || Ok(());
    let mut unlock_always_fail = || {
        unlock_calls2 += 1;
        Err("still_failing".into())
    };
    let mut hooks2 = UnifiedLockHooks {
        lock: &mut lock_ok2,
        unlock: &mut unlock_always_fail,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: None,
    };
    let res2 = deliver_with_unified_lock(&ctx, &cfg, &reg, &[], &mut hooks2);
    assert_eq!(res2.outcome, "queued");
    assert_eq!(unlock_calls2, 2, "must retry unlock at most once");
}

// ============================================================================
// 7. C1451 §4: Production-wired E2E tests (real default_channel_registry + real scripts/engines.json)
// ============================================================================

fn repo_root_m1e() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("canonicalize repo_root")
}

fn prod_env_with_engines() -> HashMap<String, String> {
    let mut env = HashMap::new();
    let scripts_dir = repo_root_m1e().join("scripts");
    env.insert(
        "CODINGHUB_SCRIPTS_DIR".into(),
        scripts_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "CODINGHUB_ENGINES_JSON".into(),
        scripts_dir.join("engines.json").to_string_lossy().into_owned(),
    );
    env
}

fn setup_roster_with_member(role: &str, engine: &str, term: &str, native_id: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("ledger")).unwrap();
    fs::write(
        tmp.path().join("ledger").join("roster.md"),
        format!(
            "# 名册\n\nmode: M\n\n## 成员\n\n\
             | 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n\
             |---|---|---|---|---|---|---|---|---|---|\n\
             | leader | leader | claude | t0 |  |  |  | local | active |  |\n\
             | {role} | {role} | {engine} | {term} | {native_id} |  |  | local | active |  |\n"
        ),
    )
    .unwrap();
    tmp
}

fn render_pty_box(payload: &str) -> String {
    let rule = "──────────────";
    if payload.is_empty() {
        return format!("{rule}\n❯\n{rule}\n");
    }
    let mut lines: Vec<&str> = payload.lines().collect();
    if lines.is_empty() {
        lines.push("");
    }
    let first = lines.remove(0);
    let mut out = format!("{rule}\n❯ {first}");
    for line in lines {
        out.push_str(&format!("\n  {line}"));
    }
    out.push_str(&format!("\n{rule}\n"));
    out
}

fn render_kimi_box(payload: &str) -> String {
    if payload.is_empty() {
        return "╭──────────────╮\n│ > │\n╰──────────────╯\n".to_string();
    }
    let mut lines: Vec<&str> = payload.lines().collect();
    if lines.is_empty() {
        lines.push("");
    }
    let first = lines.remove(0);
    let mut out = format!("╭──────────────╮\n│ > {first} │");
    for line in lines {
        out.push_str(&format!("\n│   {line} │"));
    }
    out.push_str("\n╰──────────────╯\n");
    out
}

#[test]
fn m1e_c1451_e2e_all_engines_real_registry_and_engines_json() {
    use codinghub_mail::channels::{claude_stop_hook, ext_inbox, watch};
    use codinghub_mail::steps::dispatch::default_channel_registry;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    const T0: i64 = 1_700_100_000_000;
    let base_env = prod_env_with_engines();
    let ok_paste = || -> codinghub_mail::flow::PasteFn {
        Arc::new(|_t: &str, s: &str| codinghub_mail::pty_lock::PasteOutcome {
            ok: true,
            skipped: false,
            reason: None,
            error: None,
            bytes: s.len(),
            cols: 80,
            rows: 24,
        })
    };

    // Helper: fake hc that responds live+idle for any engine and records `send` / `keys` / `label`
    let make_hc = |engine: &'static str,
                   screen_text: &'static str,
                   extra_labels: Value,
                   recorded: Arc<Mutex<Vec<Vec<String>>>>| {
        Arc::new(move |args: &[String], _ms: u64| {
            recorded.lock().unwrap().push(args.to_vec());
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => {
                    let term = args.get(1).map(String::as_str).unwrap_or("t1");
                    HcResult {
                        status: 0,
                        out: json!({
                            "name": term,
                            "address": term,
                            "state": "live",
                            "agent": engine,
                            "status": { "state": "idle", "app": engine },
                            "labels": extra_labels
                        })
                        .to_string(),
                        err: String::new(),
                        error: None,
                    }
                }
                "read" => HcResult {
                    status: 0,
                    out: screen_text.to_string(),
                    err: String::new(),
                    error: None,
                },
                _ => HcResult {
                    status: 0,
                    out: "ok".to_string(),
                    err: String::new(),
                    error: None,
                },
            }
        })
    };

    // 1a. `claude-stop-hook`: real `scripts/mail/channels/assets/claude-stop-hook.mjs` via node
    {
        let tmp = setup_roster_with_member("coder", "claude", "t-claude-hook", "");
        reset_housekeeping_throttle(Some(tmp.path()));

        let mut st_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hook-e2e-msg");
        st_ctx.project_root = Some(tmp.path().to_path_buf());
        st_ctx.seat = Some("coder".into());
        st_ctx.allow_idle_probe = true;
        st_ctx.env = base_env.clone().into_iter().collect();
        let st = claude_stop_hook::resolve_state(&st_ctx, &Map::new()).unwrap();
        fs::create_dir_all(&st.dir).unwrap();

        let hook_script = repo_root_m1e()
            .join("scripts")
            .join("mail")
            .join("channels")
            .join("assets")
            .join("claude-stop-hook.sh");
        assert!(hook_script.is_file(), "missing {}", hook_script.display());
        let ch_bin = std::env::var_os("CODINGHUB_BIN").map(PathBuf::from).filter(|p| p.is_file())
            .or_else(|| std::env::current_exe().ok()?.parent()?.parent().map(|d| d.join("codinghub")).filter(|p| p.is_file()))
            .unwrap_or_else(|| PathBuf::from("codinghub"));

        let spool_p = st.spool_path.clone();
        let log_p = st.log_path.clone();
        let counter_p = st.counter_path.clone();
        let hook_stdout = Arc::new(Mutex::new(String::new()));
        let hook_stdout_c = Arc::clone(&hook_stdout);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let runner = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                if let Ok(raw) = fs::read_to_string(&spool_p)
                    && !raw.trim().is_empty()
                {
                    let mut child = std::process::Command::new("sh")
                        .arg(&hook_script)
                        .env("CODINGHUB_BIN", &ch_bin)
                        .env("CODINGHUB_CLAUDE_HOOK_SPOOL", &spool_p)
                        .env("CODINGHUB_CLAUDE_HOOK_LOG", &log_p)
                        .env("CODINGHUB_CLAUDE_HOOK_COUNTER", &counter_p)
                        .env("CODINGHUB_CLAUDE_HOOK_MAX_CHAIN", "8")
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .expect("spawn node claude-stop-hook.mjs");
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(
                            br#"{"hook_event_name":"Stop","stop_hook_active":false}"#,
                        );
                    }
                    let out = child.wait_with_output().expect("wait claude-stop-hook.mjs");
                    assert!(
                        out.status.success(),
                        "claude-stop-hook.mjs failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    *hook_stdout_c.lock().unwrap() =
                        String::from_utf8_lossy(&out.stdout).into_owned();
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        });

        let reg = default_channel_registry(
            build_courier_ctx(CourierCtxOpts {
                root: Some(tmp.path().to_path_buf()),
                hc: None,
                hc_timeout_ms: None,
                hc_write_timeout_ms: None,
                log: None,
                breaker: None,
                paste: None,
                now: Some(Arc::new(move || T0 + 1_000)),
                sleep: Some(Arc::new(|_| {})),
                mail_stuck_remind: None,
                channel_registry: None,
                mail_spec_override: None,
                get_seat_state: Arc::new(|_| None),
                saw_typed_input: Arc::new(|_, _| false),
                gate_set_phase: Arc::new(|_, _, _| {}),
                rotating_state_safe: Arc::new(rotating_state_safe),
                env: Some(base_env.clone()),
            })
            .runtime_hooks(),
        );
        let probe = reg["claude-stop-hook"].channel.probe(&st_ctx);
        assert!(probe.available, "claude-stop-hook probe failed: {probe:?}");
        let outcome = reg["claude-stop-hook"].channel.deliver(&st_ctx);
        stop.store(true, Ordering::Relaxed);
        runner.join().unwrap();

        assert!(
            outcome.delivered,
            "real claude-stop-hook.mjs must ack delivery: {outcome:?}"
        );
        let out_str = hook_stdout.lock().unwrap().clone();
        let parsed: Value =
            serde_json::from_str(out_str.trim()).expect("claude-stop-hook stdout JSON");
        assert_eq!(parsed["decision"], "block");
        assert_eq!(parsed["reason"], "hook-e2e-msg");
    }

    // 1b. `claude` fallback to PTY cleans `claude-stop-hook` spool (real default_channel_registry + real engines.json)
    {
        let tmp = setup_roster_with_member("coder", "claude", "t-claude", "");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);

        // Pre-seed a stale claude-stop-hook spool entry for `id`
        let mut st_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
        st_ctx.project_root = Some(tmp.path().to_path_buf());
        st_ctx.seat = Some("coder".into());
        let st = claude_stop_hook::resolve_state(&st_ctx, &Map::new()).unwrap();
        fs::create_dir_all(&st.dir).unwrap();
        fs::write(
            &st.spool_path,
            format!("{}\n", json!({ "id": id, "text": "stale" })),
        )
        .unwrap();

        let pasted_buf = Arc::new(Mutex::new(String::new()));
        let pasted_for_paste = Arc::clone(&pasted_buf);
        let pasted_for_hc = Arc::clone(&pasted_buf);
        let claude_turn = Arc::new(AtomicUsize::new(1));
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: json!({
                            "name": "t-claude",
                            "address": "t-claude",
                            "state": "live",
                            "agent": "claude",
                            "status": { "state": "idle", "app": "claude" },
                            "turn": claude_turn.load(Ordering::SeqCst),
                            "labels": {}
                        })
                        .to_string(),
                        err: String::new(),
                        error: None,
                    },
                    "read" => {
                        let cur = pasted_for_hc.lock().unwrap().clone();
                        HcResult {
                            status: 0,
                            out: json!({ "text": render_pty_box(&cur), "complete": true }).to_string(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    "paste-no-enter" => {
                        if let Some(text) = args.get(2) {
                            *pasted_for_hc.lock().unwrap() = text.clone();
                        }
                        HcResult {
                            status: 0,
                            out: "ok".into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    "keys" => {
                        if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                            claude_turn.fetch_add(1, Ordering::SeqCst);
                            pasted_for_hc.lock().unwrap().clear();
                        } else if args.iter().any(|a| {
                            a.eq_ignore_ascii_case("backspace")
                                || a.eq_ignore_ascii_case("ctrl+u")
                                || a.eq_ignore_ascii_case("ctrl+c")
                                || a.eq_ignore_ascii_case("escape")
                                || a.eq_ignore_ascii_case("esc")
                        }) {
                            pasted_for_hc.lock().unwrap().clear();
                        }
                        HcResult {
                            status: 0,
                            out: "ok".into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(Arc::new(move |_t: &str, s: &str| {
                *pasted_for_paste.lock().unwrap() = s.to_string();
                codinghub_mail::pty_lock::PasteOutcome {
                    ok: true,
                    skipped: false,
                    reason: None,
                    error: None,
                    bytes: s.len(),
                    cols: 80,
                    rows: 24,
                }
            })),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None, // Uses REAL default_channel_registry()!
            mail_spec_override: None, // Uses REAL scripts/engines.json!
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(base_env.clone()),
        });
        // Sanity: real default_channel_registry has spool_cleaner for claude-stop-hook
        let real_reg = default_channel_registry(ctx.runtime_hooks());
        assert!(real_reg["claude-stop-hook"].spool_cleaner.is_some());

        let tick = run_courier_tick(&ctx);
        assert_eq!(tick.roles.len(), 1);
        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "pty");
        let remaining_spool = fs::read_to_string(&st.spool_path).unwrap_or_default();
        assert!(
            !remaining_spool.contains(&id),
            "fallback to PTY must clean sibling claude-stop-hook spool: {remaining_spool}"
        );
    }

    // 2. `pi` -> real `ext-inbox.mjs` node process delivers & acks (empty-HOME safe)
    {
        let tmp = setup_roster_with_member("coder", "pi", "t-pi", "");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);

        let mut st_ctx = ChannelContext::new("pi", PayloadKind::MailNotify, "");
        st_ctx.project_root = Some(tmp.path().to_path_buf());
        st_ctx.seat = Some("coder".into());
        let st = ext_inbox::resolve_state(&st_ctx, &Map::new()).unwrap();
        fs::create_dir_all(&st.paths.dir).unwrap();

        let ext_script = repo_root_m1e()
            .join("scripts")
            .join("mail")
            .join("channels")
            .join("assets")
            .join("ext-inbox.mjs");
        assert!(ext_script.is_file(), "missing {}", ext_script.display());
        let delivered_log = tmp.path().join("pi-ext-delivered.txt");
        let runner_js = format!(
            "import fs from 'node:fs';\n\
             import ext from 'file://{}';\n\
             const out = process.env.TEST_OUT;\n\
             ext({{\n\
               on() {{}},\n\
               sendUserMessage(text, opts) {{\n\
                 fs.appendFileSync(out, JSON.stringify({{ text, opts }}) + '\\n');\n\
               }},\n\
             }});\n\
             setTimeout(() => process.exit(0), 15000);",
            ext_script.to_string_lossy()
        );
        let mut child = std::process::Command::new("node")
            .args(["--input-type=module", "-e", &runner_js])
            .env("CODINGHUB_EXT_INBOX_DIR", &st.paths.dir)
            .env("CODINGHUB_EXT_INBOX_POLL_MS", "20")
            .env("CODINGHUB_EXT_DELIVER_AS_BUSY", "followUp")
            .env("TEST_OUT", &delivered_log)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn real node ext-inbox.mjs for pi");

        // Wait up to 4s for real ext-inbox.mjs to publish ext.state.json
        let wait_start = std::time::Instant::now();
        while !st.paths.state_path.is_file() && wait_start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            st.paths.state_path.is_file(),
            "real ext-inbox.mjs did not write {}",
            st.paths.state_path.display()
        );

        let hc_calls = Arc::new(Mutex::new(Vec::new()));
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(make_hc("pi", "› \n", json!({}), Arc::clone(&hc_calls))),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(ok_paste()),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(base_env.clone()),
        });
        let tick = run_courier_tick(&ctx);
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "ext-inbox");
        let delivered = fs::read_to_string(&delivered_log).unwrap_or_default();
        assert!(
            delivered.contains("codinghub mail read"),
            "real ext-inbox.mjs for pi must receive mail notification: {delivered}"
        );
    }

    // 3. `agy` -> real `watch-once.mjs` node process wakes & prints NEWMAIL
    {
        let tmp = setup_roster_with_member("coder", "agy", "t-agy", "");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);

        let mut st_ctx = ChannelContext::new("agy", PayloadKind::MailNotify, "");
        st_ctx.project_root = Some(tmp.path().to_path_buf());
        st_ctx.seat = Some("coder".into());
        st_ctx.env = base_env.clone().into_iter().collect();
        let st = watch::resolve_state(&st_ctx, &Map::new()).unwrap();
        fs::create_dir_all(&st.paths.dir).unwrap();

        let watch_script = repo_root_m1e()
            .join("scripts")
            .join("mail")
            .join("channels")
            .join("assets")
            .join("watch-once.sh");
        assert!(watch_script.is_file(), "missing {}", watch_script.display());
        let ch_bin = std::env::var_os("CODINGHUB_BIN").map(PathBuf::from).filter(|p| p.is_file())
            .or_else(|| std::env::current_exe().ok()?.parent()?.parent().map(|d| d.join("codinghub")).filter(|p| p.is_file()))
            .unwrap_or_else(|| PathBuf::from("codinghub"));
        let child = std::process::Command::new("sh")
            .arg(&watch_script)
            .env("CODINGHUB_BIN", &ch_bin)
            .arg("--dir")
            .arg(&st.paths.dir)
            .arg("--poll-ms")
            .arg("20")
            .arg("--ttl-ms")
            .arg("10000")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn real node watch-once.mjs for agy");

        let wait_start = std::time::Instant::now();
        while !st.paths.state_path.is_file() && wait_start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            st.paths.state_path.is_file(),
            "real watch-once.mjs did not write {}",
            st.paths.state_path.display()
        );

        let hc_calls = Arc::new(Mutex::new(Vec::new()));
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(make_hc("agy", "› \n", json!({}), Arc::clone(&hc_calls))),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(ok_paste()),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(base_env.clone()),
        });
        let tick = run_courier_tick(&ctx);
        let watch_out = child.wait_with_output().expect("wait watch-once.mjs");
        assert!(
            watch_out.status.success(),
            "watch-once.mjs exited non-zero: {}",
            String::from_utf8_lossy(&watch_out.stderr)
        );
        let watch_stdout = String::from_utf8_lossy(&watch_out.stdout);
        assert!(
            watch_stdout.contains("NEWMAIL") && watch_stdout.contains("codinghub mail read"),
            "watch-once.mjs stdout must include NEWMAIL and notification text: {watch_stdout}"
        );

        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "watch");
    }

    // 4. `kimi` -> D-141/I-539 rejects non-seat engine as dead (`unsupported_seat_engine`), never PTY delivered
    {
        let tmp = setup_roster_with_member("coder", "kimi", "t-kimi", "");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);
        let pasted_buf = Arc::new(Mutex::new(String::new()));
        let pasted_for_paste = Arc::clone(&pasted_buf);
        let pasted_for_hc = Arc::clone(&pasted_buf);
        let kimi_turn = Arc::new(AtomicUsize::new(1));
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: json!({
                            "name": "t-kimi",
                            "address": "t-kimi",
                            "state": "live",
                            "agent": "kimi",
                            "status": { "state": "idle", "app": "kimi" },
                            "turn": kimi_turn.load(Ordering::SeqCst),
                            "labels": {}
                        })
                        .to_string(),
                        err: String::new(),
                        error: None,
                    },
                    "read" => {
                        let cur = pasted_for_hc.lock().unwrap().clone();
                        HcResult {
                            status: 0,
                            out: json!({ "text": render_kimi_box(&cur), "complete": true }).to_string(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    "paste-no-enter" => {
                        if let Some(text) = args.get(2) {
                            *pasted_for_hc.lock().unwrap() = text.clone();
                        }
                        HcResult { status: 0, out: "ok".into(), err: String::new(), error: None }
                    }
                    _ => HcResult { status: 0, out: "ok".into(), err: String::new(), error: None },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(Arc::new(move |_t: &str, s: &str| {
                *pasted_for_paste.lock().unwrap() = s.to_string();
                codinghub_mail::pty_lock::PasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: s.len(), cols: 80, rows: 24 }
            })),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(base_env.clone()),
        });
        let tick = run_courier_tick(&ctx);
        assert_eq!(tick.roles[0].outcome, "dead", "{tick:?}");
        assert_eq!(tick.roles[0].reason.as_deref(), Some("unsupported_seat_engine"), "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["state"], "dead");
        assert_eq!(rec["deadReason"], "unsupported_seat_engine");
        assert!(pasted_buf.lock().unwrap().is_empty(), "kimi must never receive PTY paste");
    }

    // 5. `opencode` -> real HTTP server (`opencode-http`) chosen first (including freshPreCapturedId on rotate)
    {
        let tmp = setup_roster_with_member("coder", "opencode", "t-oc", "ses_old_1");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);
        // Mark as rotate-first-sentence with freshPreCapturedId (C1469 §一.1: strict type == "rotate_first_sentence")
        let mut p = Map::new();
        p.insert("type".into(), json!("rotate_first_sentence"));
        p.insert("freshPreCapturedId".into(), json!("ses_fresh_rot"));
        transition_mail(tmp.path(), "coder", &id, p, None).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = Arc::clone(&seen_paths);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_string();
                        seen_c.lock().unwrap().push(path);
                        let body = r#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let svc_path = tmp
            .path()
            .join(".local")
            .join("state")
            .join("opencode")
            .join("service.json");
        fs::create_dir_all(svc_path.parent().unwrap()).unwrap();
        fs::write(
            &svc_path,
            json!({"url": format!("http://127.0.0.1:{port}"), "password": "pw"}).to_string(),
        )
        .unwrap();
        let mut env_oc = base_env.clone();
        env_oc.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());

        let hc_calls = Arc::new(Mutex::new(Vec::new()));
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(make_hc("opencode", "› \n", json!({}), Arc::clone(&hc_calls))),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(ok_paste()),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(env_oc),
        });
        let tick = run_courier_tick(&ctx);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();

        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "opencode-http");
        assert!(
            seen_paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "/api/session/ses_fresh_rot/prompt"),
            "rotate-first-sentence must deliver to freshPreCapturedId: {:?}",
            seen_paths.lock().unwrap()
        );
    }

    // 6. `codex` -> real `codex-app-server` UDS WebSocket server delivers & marks notified
    {
        use std::os::unix::net::UnixListener;
        fn sha1_ws(input: &[u8]) -> [u8; 20] {
            let mut h: [u32; 5] = [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ];
            let bit_len = (input.len() as u64) * 8;
            let mut msg = input.to_vec();
            msg.push(0x80);
            while (msg.len() % 64) != 56 {
                msg.push(0);
            }
            msg.extend_from_slice(&bit_len.to_be_bytes());
            for chunk in msg.chunks_exact(64) {
                let mut w = [0u32; 80];
                for i in 0..16 {
                    w[i] = u32::from_be_bytes([
                        chunk[i * 4],
                        chunk[i * 4 + 1],
                        chunk[i * 4 + 2],
                        chunk[i * 4 + 3],
                    ]);
                }
                for i in 16..80 {
                    w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
                }
                let [mut a, mut b, mut c, mut d, mut e] = h;
                for (i, &wi) in w.iter().enumerate() {
                    let (f, k) = match i {
                        0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                        20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                        40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                        _ => (b ^ c ^ d, 0xCA62_C1D6),
                    };
                    let temp = a
                        .rotate_left(5)
                        .wrapping_add(f)
                        .wrapping_add(e)
                        .wrapping_add(k)
                        .wrapping_add(wi);
                    e = d;
                    d = c;
                    c = b.rotate_left(30);
                    b = a;
                    a = temp;
                }
                h[0] = h[0].wrapping_add(a);
                h[1] = h[1].wrapping_add(b);
                h[2] = h[2].wrapping_add(c);
                h[3] = h[3].wrapping_add(d);
                h[4] = h[4].wrapping_add(e);
            }
            let mut out = [0u8; 20];
            for (i, word) in h.iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
            }
            out
        }
        fn b64_ws(input: &[u8]) -> String {
            const T: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in input.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
                let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
                let t = (b0 << 16) | (b1 << 8) | b2;
                out.push(T[((t >> 18) & 0x3f) as usize] as char);
                out.push(T[((t >> 12) & 0x3f) as usize] as char);
                out.push(if chunk.len() > 1 { T[((t >> 6) & 0x3f) as usize] as char } else { '=' });
                out.push(if chunk.len() > 2 { T[(t & 0x3f) as usize] as char } else { '=' });
            }
            out
        }
        fn ws_send<S: Write>(s: &mut S, text: &str) {
            let b = text.as_bytes();
            let mut f = Vec::with_capacity(b.len() + 10);
            f.push(0x81);
            if b.len() < 126 {
                f.push(b.len() as u8);
            } else {
                f.push(126);
                f.extend_from_slice(&(b.len() as u16).to_be_bytes());
            }
            f.extend_from_slice(b);
            let _ = s.write_all(&f);
            let _ = s.flush();
        }
        fn ws_read<S: Read>(s: &mut S) -> Option<String> {
            let mut hdr = [0u8; 2];
            s.read_exact(&mut hdr).ok()?;
            if (hdr[0] & 0x0f) == 0x8 {
                return None;
            }
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                s.read_exact(&mut ext).ok()?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                s.read_exact(&mut ext).ok()?;
                len = u64::from_be_bytes(ext) as usize;
            }
            let mut mask = [0u8; 4];
            if masked {
                s.read_exact(&mut mask).ok()?;
            }
            let mut payload = vec![0u8; len];
            s.read_exact(&mut payload).ok()?;
            if masked {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i & 3];
                }
            }
            Some(String::from_utf8_lossy(&payload).into_owned())
        }

        codinghub_mail::channels::codex_app_server::reset_in_flight_state();
        let tmp = setup_roster_with_member("coder", "codex", "t-codex", "thr_codex_e2e");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);

        let sock_path = tmp.path().join("codex-e2e.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let turn_starts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let turn_starts_c = Arc::clone(&turn_starts);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let ts = Arc::clone(&turn_starts_c);
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 1024];
                            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                match stream.read(&mut chunk) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                }
                            }
                            let key = String::from_utf8_lossy(&buf)
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("sec-websocket-key")
                                        .then(|| v.trim().to_string())
                                })
                                .unwrap_or_default();
                            let accept = b64_ws(&sha1_ws(
                                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
                            ));
                            let resp = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            while let Some(text) = ws_read(&mut stream) {
                                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                                    continue;
                                };
                                let method =
                                    msg.get("method").and_then(Value::as_str).unwrap_or("");
                                let idv = msg.get("id").cloned();
                                match method {
                                    "initialize" => {
                                        if let Some(i) = idv {
                                            ws_send(
                                                &mut stream,
                                                &json!({"jsonrpc":"2.0","id":i,"result":{"userAgent":"codex-e2e"}}).to_string(),
                                            );
                                        }
                                    }
                                    "thread/loaded/list" => {
                                        if let Some(i) = idv {
                                            ws_send(
                                                &mut stream,
                                                &json!({"jsonrpc":"2.0","id":i,"result":["thr_codex_e2e"]}).to_string(),
                                            );
                                        }
                                    }
                                    "turn/start" => {
                                        let tid = msg["params"]["threadId"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        let txt = msg["params"]["input"][0]["text"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        ts.lock().unwrap().push((tid, txt));
                                        if let Some(i) = idv {
                                            ws_send(
                                                &mut stream,
                                                &json!({"jsonrpc":"2.0","id":i,"result":{"turn":{"id":"turn-e2e-1"}}}).to_string(),
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let fg_argv = format!("codex --remote unix://{}", sock_path.to_string_lossy());
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: json!({
                            "name": "t-codex",
                            "address": "t-codex",
                            "state": "live",
                            "agent": "codex",
                            "status": { "state": "idle", "app": "codex" },
                            "foreground": { "argv": fg_argv },
                            "labels": {}
                        })
                        .to_string(),
                        err: String::new(),
                        error: None,
                    },
                    "read" => HcResult {
                        status: 0,
                        out: "› \n".into(),
                        err: String::new(),
                        error: None,
                    },
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(ok_paste()),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(base_env.clone()),
        });
        let tick = run_courier_tick(&ctx);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();

        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "codex-app-server");
        assert!(rec["notifiedAt"].as_i64().unwrap_or(0) > 0);
        let starts = turn_starts.lock().unwrap();
        assert_eq!(starts.len(), 1, "codex turn/start must fire once: {starts:?}");
        assert_eq!(starts[0].0, "thr_codex_e2e");
        assert!(starts[0].1.contains("codinghub mail read"), "{starts:?}");
    }

    // 7. `omp` -> real `ext-inbox.mjs` node process delivers & marks notified
    {
        let tmp = setup_roster_with_member("coder", "omp", "t-omp", "");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "coder", T0);

        let mut st_ctx = ChannelContext::new("omp", PayloadKind::MailNotify, "");
        st_ctx.project_root = Some(tmp.path().to_path_buf());
        st_ctx.seat = Some("coder".into());
        let st = ext_inbox::resolve_state(&st_ctx, &Map::new()).unwrap();
        fs::create_dir_all(&st.paths.dir).unwrap();

        let ext_script = repo_root_m1e()
            .join("scripts")
            .join("mail")
            .join("channels")
            .join("assets")
            .join("ext-inbox.mjs");
        let delivered_log = tmp.path().join("omp-ext-delivered.txt");
        let runner_js = format!(
            "import fs from 'node:fs';\n\
             import ext from 'file://{}';\n\
             const out = process.env.TEST_OUT;\n\
             ext({{\n\
               on() {{}},\n\
               sendUserMessage(text, opts) {{\n\
                 fs.appendFileSync(out, JSON.stringify({{ text, opts }}) + '\\n');\n\
               }},\n\
             }});\n\
             setTimeout(() => process.exit(0), 15000);",
            ext_script.to_string_lossy()
        );
        let mut child = std::process::Command::new("node")
            .args(["--input-type=module", "-e", &runner_js])
            .env("CODINGHUB_EXT_INBOX_DIR", &st.paths.dir)
            .env("CODINGHUB_EXT_INBOX_POLL_MS", "20")
            .env("CODINGHUB_EXT_DELIVER_AS_BUSY", "followUp")
            .env("TEST_OUT", &delivered_log)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn real node ext-inbox.mjs for omp");

        let wait_start = std::time::Instant::now();
        while !st.paths.state_path.is_file() && wait_start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(st.paths.state_path.is_file());

        let hc_calls = Arc::new(Mutex::new(Vec::new()));
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(make_hc("omp", "› \n", json!({}), Arc::clone(&hc_calls))),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: Some(ok_paste()),
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(base_env),
        });
        let tick = run_courier_tick(&ctx);
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec = read_mail(tmp.path(), "coder", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "ext-inbox");
        assert!(rec["notifiedAt"].as_i64().unwrap_or(0) > 0);
        let delivered = fs::read_to_string(&delivered_log).unwrap_or_default();
        assert!(
            delivered.contains("codinghub mail read"),
            "real ext-inbox.mjs for omp must receive mail notification: {delivered}"
        );
    }
}

#[test]
fn m1e_c1451_e2e_five_gates_zero_bytes_delivered() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    const T0: i64 = 1_700_200_000_000;

    // Spin up a real listening socket channel that counts EVERY received byte.
    struct ByteCountingChannel {
        sock_path: std::path::PathBuf,
    }
    impl MailChannel for ByteCountingChannel {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "byte-sock",
                needs: &["screen"],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
            use std::io::Write;
            use std::os::unix::net::UnixStream;
            if let Ok(mut s) = UnixStream::connect(&self.sock_path) {
                let _ = s.write_all(ctx.payload.as_bytes());
                let _ = s.flush();
                ChannelOutcome::delivered("byte-sock", None)
            } else {
                ChannelOutcome::failed("byte-sock", "connect_failed")
            }
        }
        fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
            None
        }
    }

    let cases: Vec<(&str, &str, Value, Option<CoreSeatState>)> = vec![
        (
            "rotating",
            "rotating",
            json!({
                "name": "t1", "state": "live", "agent": "claude",
                "status": { "state": "idle", "app": "claude" },
                "labels": { "codinghub.lifecycle": "rotating" }
            }),
            None,
        ),
        (
            "foregroundBusy",
            "foreground_working",
            json!({
                "name": "t1", "state": "live", "agent": "claude",
                "status": { "state": "idle", "app": "claude" },
                "labels": {}
            }),
            Some(CoreSeatState {
                state: "working".into(),
                probe_tier: Some("primary".into()),
                terminal_live: Some(true),
                foreground_busy: Some(true),
                ..Default::default()
            }),
        ),
        (
            "background_busy",
            "no_input_box",
            json!({
                "name": "t1", "state": "live", "agent": "claude",
                "status": { "state": "busy", "app": "claude" },
                "labels": {}
            }),
            None,
        ),
        (
            "blocked_auth_card",
            "blocked",
            json!({
                "name": "t1", "state": "live", "agent": "claude",
                "status": { "state": "blocked", "app": "claude" },
                "labels": {}
            }),
            None,
        ),
        (
            "foreign_lock",
            "lock_busy",
            json!({
                "name": "t1", "state": "live", "agent": "claude",
                "status": { "state": "idle", "app": "claude" },
                "labels": {
                    "codinghub.pty_lock": "foreign-owner-999",
                    "codinghub.pty_lock_at": (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64)
                        .to_string(),
                    "codinghub.pty_lock_ttl": "120000"
                }
            }),
            None,
        ),
    ];

    for (name, expected_hold, hc_json, core_state) in cases {
        let tmp = setup_mail_project();
        reset_housekeeping_throttle(Some(tmp.path()));
        let _id = enqueue_one(tmp.path(), "supervisor", T0);

        let sock_path = tmp.path().join(format!("gate-{name}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let bytes_received = Arc::new(AtomicUsize::new(0));
        let bytes_c = Arc::clone(&bytes_received);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let mut buf = Vec::new();
                        let _ = s.read_to_end(&mut buf);
                        bytes_c.fetch_add(buf.len(), Ordering::SeqCst);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let mut reg = BTreeMap::new();
        reg.insert(
            "byte-sock".into(),
            RegisteredChannel {
                channel: Arc::new(ByteCountingChannel { sock_path }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let hc_out = hc_json.to_string();
        let read_out = if name == "background_busy" {
            json!({ "text": "Working on task...\n", "complete": true }).to_string()
        } else {
            json!({ "text": render_pty_box(""), "complete": true }).to_string()
        };
        let cs = core_state.clone();
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                if args.first().map(String::as_str) == Some("read") {
                    return HcResult {
                        status: 0,
                        out: read_out.clone(),
                        err: String::new(),
                        error: None,
                    };
                }
                HcResult {
                    status: 0,
                    out: hc_out.clone(),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["byte-sock".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(move |_| cs.clone()),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });

        let tick = run_courier_tick(&ctx);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();

        assert_eq!(
            bytes_received.load(Ordering::SeqCst),
            0,
            "gate `{name}` MUST block delivery with 0 bytes received (tick={tick:?})"
        );
        let got_reason = tick
            .roles
            .first()
            .and_then(|r| r.reason.as_deref().or(r.hold.as_deref()));
        assert_eq!(
            got_reason,
            Some(expected_hold),
            "gate `{name}` must report exact hold/reason `{expected_hold}` (tick={tick:?})"
        );
    }
}

#[test]
fn m1e_c1451_e2e_concurrent_couriers_and_hung_seat_isolation() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    const T0: i64 = 1_700_300_000_000;
    let base_env = prod_env_with_engines();

    // Part A: 2 concurrent couriers on the same seat using REAL `default_channel_registry` (`opencode-http`) -> delivered ONCE
    {
        let tmp = setup_roster_with_member("supervisor", "opencode", "t1", "ses_dup_1");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "supervisor", T0);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let deliveries = Arc::new(AtomicUsize::new(0));
        let deliveries_c = Arc::clone(&deliveries);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let d = Arc::clone(&deliveries_c);
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            if req.contains("/prompt") {
                                std::thread::sleep(Duration::from_millis(80));
                                d.fetch_add(1, Ordering::SeqCst);
                            }
                            let body = r#"{"ok":true}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let svc_path = tmp
            .path()
            .join(".local")
            .join("state")
            .join("opencode")
            .join("service.json");
        fs::create_dir_all(svc_path.parent().unwrap()).unwrap();
        fs::write(
            &svc_path,
            json!({"url": format!("http://127.0.0.1:{port}"), "password": "pw"}).to_string(),
        )
        .unwrap();
        let mut env_oc = base_env.clone();
        env_oc.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());

        let root_path = tmp.path().to_path_buf();
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let r = root_path.clone();
            let env_c = env_oc.clone();
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let ctx = build_courier_ctx(CourierCtxOpts {
                    root: Some(r),
                    hc: Some(Arc::new(|args: &[String], _ms: u64| {
                        let term = args.get(1).map(String::as_str).unwrap_or("t1");
                        HcResult {
                            status: 0,
                            out: json!({
                                "name": term,
                                "address": term,
                                "state": "live",
                                "agent": "opencode",
                                "status": { "state": "idle", "app": "opencode" },
                                "labels": {}
                            })
                            .to_string(),
                            err: String::new(),
                            error: None,
                        }
                    })),
                    hc_timeout_ms: Some(1_000),
                    hc_write_timeout_ms: Some(1_000),
                    log: None,
                    breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
                    paste: None,
                    now: Some(Arc::new(move || T0 + 1_000)),
                    sleep: Some(Arc::new(|_| {})),
                    mail_stuck_remind: None,
                    channel_registry: None, // REAL default_channel_registry!
                    mail_spec_override: None,
                    get_seat_state: Arc::new(|_| None),
                    saw_typed_input: Arc::new(|_, _| false),
                    gate_set_phase: Arc::new(|_, _, _| {}),
                    rotating_state_safe: Arc::new(rotating_state_safe),
                    env: Some(env_c),
                });
                b.wait();
                run_courier_tick(&ctx)
            }));
        }
        for h in handles {
            let _ = h.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();

        assert_eq!(
            deliveries.load(Ordering::SeqCst),
            1,
            "2 concurrent couriers on same seat (real default_channel_registry) must deliver ONCE"
        );
        let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
        assert_eq!(rec["notifiedVia"], "opencode-http");
    }

    // Part B: 1 hung seat (`seat_hung` stalling HTTP) times out cleanly via REAL `default_channel_registry` and does NOT block `seat_ok`
    {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("ledger")).unwrap();
        fs::write(
            tmp.path().join("ledger").join("roster.md"),
            concat!(
                "# 名册\n\n## 成员\n\n",
                "| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n",
                "|---|---|---|---|---|---|---|---|---|---|\n",
                "| leader | leader | claude | t0 |  |  |  | local | active |  |\n",
                "| seat_hung | seat_hung | opencode | t1 | ses_hung |  |  | local | active |  |\n",
                "| seat_ok | seat_ok | opencode | t2 | ses_ok |  |  | local | active |  |\n",
            ),
        )
        .unwrap();
        reset_housekeeping_throttle(Some(tmp.path()));
        let _id_hung = enqueue_one(tmp.path(), "seat_hung", T0);
        let id_ok = enqueue_one(tmp.path(), "seat_ok", T0);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let stop_inner = Arc::clone(&stop_c);
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            if req.contains("ses_hung") && req.contains("/prompt") {
                                // Stall until test ends (exceeds ackTimeoutMs)
                                for _ in 0..80 {
                                    if stop_inner.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(50));
                                }
                                return;
                            }
                            let body = r#"{"ok":true}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let svc_path = tmp
            .path()
            .join(".local")
            .join("state")
            .join("opencode")
            .join("service.json");
        fs::create_dir_all(svc_path.parent().unwrap()).unwrap();
        fs::write(
            &svc_path,
            json!({"url": format!("http://127.0.0.1:{port}"), "password": "pw"}).to_string(),
        )
        .unwrap();
        let mut env_oc = base_env;
        env_oc.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());

        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let term = args.get(1).map(String::as_str).unwrap_or("t1");
                HcResult {
                    status: 0,
                    out: json!({
                        "name": term,
                        "address": term,
                        "state": "live",
                        "agent": "opencode",
                        "status": { "state": "idle", "app": "opencode" },
                        "labels": {}
                    })
                    .to_string(),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None, // REAL default_channel_registry!
            mail_spec_override: Some(Arc::new(|_| {
                let mut cp = BTreeMap::new();
                cp.insert(
                    "opencode-http".into(),
                    map_from(json!({ "ackTimeoutMs": 300 })),
                );
                Some(EngineMailConfig {
                    channels: vec!["opencode-http".into()],
                    channel: cp,
                    retry_wait_ms: 20,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(env_oc),
        });

        let started = Instant::now();
        let tick = run_courier_tick(&ctx);
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();

        assert!(
            elapsed < Duration::from_secs(3),
            "hung seat must be bounded by ackTimeoutMs + grace, not hang tick (elapsed={elapsed:?})"
        );
        let ok_rec = read_mail(tmp.path(), "seat_ok", &id_ok).unwrap();
        assert_eq!(
            ok_rec["notifiedVia"], "opencode-http",
            "healthy seat_ok must still be delivered despite seat_hung (tick={tick:?})"
        );
    }
}

#[test]
fn m1e_c1451_e2e_system_now_recover_manual_send_and_stuck_osc() {
    use codinghub_mail::flow::manual_send;
    use codinghub_mail::mail::list_queue;
    use codinghub_mail::steps::confirm::{
        advance_stuck_letters_with_osc, default_mail_stuck_reminder, OscWriteResult,
    };

    const T0: i64 = 1_700_400_000_000;

    // 1. deliver_system_now rotating guard (non-passable enqueued_id cannot bypass rotating)
    {
        let tmp = setup_mail_project();
        let non_passable_id = enqueue_one(tmp.path(), "supervisor", T0);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: json!({
                    "name": "t1", "state": "live", "agent": "claude",
                    "status": { "state": "idle", "app": "claude" },
                    "labels": { "codinghub.lifecycle": "rotating" }
                })
                .to_string(),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                msg_type: Some("task".into()),
                enqueued_id: Some(non_passable_id),
                await_ms: 0,
                ..Default::default()
            },
        );
        assert!(!res.ok);
        assert_eq!(res.hold.as_deref(), Some("rotating"));
    }

    // 2. manual_send: placeholder probe-clear failure NEVER returns ok: true
    {
        let tmp = setup_mail_project();
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    },
                    "read" => HcResult {
                        status: 0,
                        // Placeholder-looking box text that requires probe-clear
                        out: "❯ Try \"refactor utils\"\n".into(),
                        err: String::new(),
                        error: None,
                    },
                    "keys" => HcResult {
                        status: 1,
                        out: String::new(),
                        err: "keys_failed".into(),
                        error: Some("keys_failed".into()),
                    },
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = manual_send(&ctx, "t1", Some("supervisor"));
        assert!(
            !res.ok,
            "manual_send must NEVER return ok: true when placeholder probe-clear fails: {res:?}"
        );
    }

    // 3. 30/60 min stuck reminders: non-leader -> leader queue; leader -> watchdog + 30s OSC retry; rotating skipped
    {
        let tmp = setup_roster_with_member("supervisor", "claude", "t-sup", "");
        let timings = codinghub_mail::constants::StuckTimings {
            retry_ms: 30_000,
            escalate_ms: 10_000,
            unhandled_ms: 60_000,
        };

        // (a) Rotating / awaiting_rotate hold is skipped while rotating
        let id_rot = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p_rot = Map::new();
        p_rot.insert("holdReason".into(), json!("awaiting_rotate"));
        p_rot.insert("holdSince".into(), json!(T0));
        transition_mail(tmp.path(), "supervisor", &id_rot, p_rot, None).unwrap();

        let env_bt = BTreeMap::new();
        let osc_ok = || OscWriteResult {
            ok: true,
            pid: None,
            via: None,
            reason: None,
        };
        let osc_busy = || OscWriteResult {
            ok: false,
            pid: None,
            via: None,
            reason: Some("tty_busy".into()),
        };
        let out_rot = advance_stuck_letters_with_osc(
            tmp.path(),
            T0 + 15_000,
            timings,
            &env_bt,
            |req| default_mail_stuck_reminder(tmp.path(), req, None, |_t, _m| osc_ok()),
            None::<fn(&str, &str) -> OscWriteResult>,
        );
        assert!(
            out_rot.escalated.is_empty(),
            "rotating hold must be skipped by stuck escalation"
        );

        // (b) Non-leader (`supervisor`) stuck -> enqueues reminder in `leader` queue
        let mut p_norm = Map::new();
        p_norm.insert("holdReason".into(), json!("no_input_box"));
        p_norm.insert("holdSince".into(), json!(T0));
        transition_mail(tmp.path(), "supervisor", &id_rot, p_norm, None).unwrap();

        let out_sup = advance_stuck_letters_with_osc(
            tmp.path(),
            T0 + 15_000,
            timings,
            &env_bt,
            |req| default_mail_stuck_reminder(tmp.path(), req, None, |_t, _m| osc_ok()),
            None::<fn(&str, &str) -> OscWriteResult>,
        );
        assert_eq!(out_sup.escalated.len(), 1);
        let leader_q = list_queue(tmp.path(), "leader");
        assert!(
            !leader_q.is_empty(),
            "non-leader stuck reminder must enqueue mail to leader"
        );

        // (c) `leader` stuck -> watchdog + OSC failed initially, retried after 30s (not before)
        let id_lead = enqueue_one(tmp.path(), "leader", T0);
        let mut p_lead = Map::new();
        p_lead.insert("holdReason".into(), json!("no_input_box"));
        p_lead.insert("holdSince".into(), json!(T0));
        transition_mail(tmp.path(), "leader", &id_lead, p_lead, None).unwrap();

        let osc_attempts = Arc::new(AtomicUsize::new(0));
        let osc_a1 = Arc::clone(&osc_attempts);
        let out_l1 = advance_stuck_letters_with_osc(
            tmp.path(),
            T0 + 15_000,
            timings,
            &env_bt,
            |req| {
                default_mail_stuck_reminder(tmp.path(), req, None, |_t, _m| {
                    osc_a1.fetch_add(1, Ordering::SeqCst);
                    osc_busy()
                })
            },
            Some(|_t: &str, _m: &str| osc_busy()),
        );
        assert_eq!(out_l1.escalated.len(), 1);
        assert_eq!(osc_attempts.load(Ordering::SeqCst), 1);

        // 10s later (< 30s): OSC retry must NOT fire yet
        let osc_a2 = Arc::clone(&osc_attempts);
        let _ = advance_stuck_letters_with_osc(
            tmp.path(),
            T0 + 25_000,
            timings,
            &env_bt,
            |_req| ReminderOutcome {
                ok: true,
                via: "noop".into(),
                term: None,
                osc: None,
                osc_reason: None,
            },
            Some(move |_t: &str, _m: &str| {
                osc_a2.fetch_add(1, Ordering::SeqCst);
                osc_ok()
            }),
        );
        assert_eq!(
            osc_attempts.load(Ordering::SeqCst),
            1,
            "OSC retry must wait 30s"
        );

        // 35s after initial (>= 30s): OSC retry fires and succeeds!
        let osc_a3 = Arc::clone(&osc_attempts);
        let _ = advance_stuck_letters_with_osc(
            tmp.path(),
            T0 + 50_000,
            timings,
            &env_bt,
            |_req| ReminderOutcome {
                ok: true,
                via: "noop".into(),
                term: None,
                osc: None,
                osc_reason: None,
            },
            Some(move |_t: &str, _m: &str| {
                osc_a3.fetch_add(1, Ordering::SeqCst);
                osc_ok()
            }),
        );
        assert_eq!(
            osc_attempts.load(Ordering::SeqCst),
            2,
            "OSC retry must fire once 30s elapsed"
        );
    }
}

// ============================================================================
// C1469 Regression & Acceptance Tests (§一–§四)
// ============================================================================

#[test]
fn m1e_c1469_rotate_first_sentence_strict_matching() {
    const T0: i64 = 1_700_500_000_000;

    struct CaptureSessionChannel {
        seen_sessions: Arc<Mutex<Vec<Option<String>>>>,
    }
    impl MailChannel for CaptureSessionChannel {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "cap-sess",
                needs: &[],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
            let eff = if ctx.is_rotate_first_sentence {
                ctx.fresh_pre_captured_id
                    .clone()
                    .or_else(|| ctx.native_id.clone())
            } else {
                ctx.native_id.clone()
            };
            self.seen_sessions.lock().unwrap().push(eff);
            ChannelOutcome::delivered("cap-sess", None)
        }
        fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }

    let make_ctx = |root: &std::path::Path, seen: Arc<Mutex<Vec<Option<String>>>>| {
        let mut reg = BTreeMap::new();
        reg.insert(
            "cap-sess".into(),
            RegisteredChannel {
                channel: Arc::new(CaptureSessionChannel {
                    seen_sessions: seen,
                }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        build_courier_ctx(CourierCtxOpts {
            root: Some(root.to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let term = args.get(1).map(String::as_str).unwrap_or("t1");
                HcResult {
                    status: 0,
                    out: live_claude_hc_json(term, "idle"),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["cap-sess".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        })
    };

    // Case A: non-rotate letter carrying legacy `rotateFirstSentence: true` + `freshPreCapturedId`
    // MUST NOT override session_id (must keep roster session `ses_roster`).
    {
        let tmp = setup_roster_with_member("supervisor", "claude", "t1", "ses_roster");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut patch = Map::new();
        patch.insert("type".into(), json!("task"));
        patch.insert("rotateFirstSentence".into(), json!(true));
        patch.insert("freshPreCapturedId".into(), json!("ses_wrong_override"));
        transition_mail(tmp.path(), "supervisor", &id, patch, None).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let ctx = make_ctx(tmp.path(), Arc::clone(&seen));
        let tick = run_courier_tick(&ctx);
        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[Some("ses_roster".to_string())],
            "only type == rotate_first_sentence may override session_id"
        );
    }

    // Case B: batch containing a `rotate_first_sentence` letter WITHOUT `freshPreCapturedId`
    // and a sibling regular letter WITH `freshPreCapturedId`: MUST NOT borrow from sibling!
    {
        let tmp = setup_roster_with_member("supervisor", "claude", "t1", "ses_roster");
        reset_housekeeping_throttle(Some(tmp.path()));
        let id_rot = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p1 = Map::new();
        p1.insert("type".into(), json!("rotate_first_sentence"));
        transition_mail(tmp.path(), "supervisor", &id_rot, p1, None).unwrap();

        let id_other = enqueue_one(tmp.path(), "supervisor", T0 + 1);
        let mut p2 = Map::new();
        p2.insert("type".into(), json!("task"));
        p2.insert("freshPreCapturedId".into(), json!("ses_sibling_leak"));
        transition_mail(tmp.path(), "supervisor", &id_other, p2, None).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let ctx = make_ctx(tmp.path(), Arc::clone(&seen));
        let tick = run_courier_tick(&ctx);
        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[Some("ses_roster".to_string())],
            "must NOT take freshPreCapturedId from a sibling non-rotate letter"
        );
    }

    // Case C: `deliver_system_now` with `DeliverSystemNowOpts.fresh_pre_captured_id`
    {
        let tmp = setup_roster_with_member("supervisor", "claude", "t1", "ses_roster");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let ctx = make_ctx(tmp.path(), Arc::clone(&seen));
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "welcome after rotate",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                msg_type: Some("rotate_first_sentence".into()),
                fresh_pre_captured_id: Some("ses_sys_fresh".into()),
                await_ms: 0,
                ..Default::default()
            },
        );
        assert!(res.ok, "deliver_system_now rotate_first_sentence failed: {res:?}");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[Some("ses_sys_fresh".to_string())],
            "deliver_system_now must honor opts.fresh_pre_captured_id"
        );
    }
}

#[test]
fn m1e_c1469_timeout_cancel_zero_writes_after_3s_and_stuck_lock() {
    use codinghub_mail::steps::dispatch::default_channel_registry;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    const T0: i64 = 1_700_510_000_000;

    // 1. default_channel_registry populates default_params from param_specs() (`pty` = 15s)
    {
        let tmp = setup_mail_project();
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: None,
            hc_timeout_ms: None,
            hc_write_timeout_ms: None,
            log: None,
            breaker: None,
            paste: None,
            now: Some(Arc::new(move || T0)),
            sleep: None,
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let reg = default_channel_registry(ctx.runtime_hooks());
        let pty_ack = reg["pty"]
            .default_params
            .get("ackTimeoutMs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        assert!(
            (pty_ack - 15_000.0).abs() < 1.0,
            "pty default ackTimeoutMs must be 15000ms from param_specs, got {pty_ack}"
        );
    }

    // 2. Cooperative channel cancelled on timeout: 0 writes EVEN AFTER waiting 3 more seconds!
    {
        struct CoopSlowWriter {
            writes: Arc<AtomicUsize>,
        }
        impl MailChannel for CoopSlowWriter {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "coop-slow",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
                // Sleep in small increments, checking cooperative cancel before irreversible write
                for _ in 0..30 {
                    if ctx.is_cancelled() {
                        return ChannelOutcome::failed("coop-slow", "cancelled");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if ctx.is_cancelled() {
                    return ChannelOutcome::failed("coop-slow", "cancelled");
                }
                self.writes.fetch_add(1, Ordering::SeqCst);
                ChannelOutcome::delivered("coop-slow", None)
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }

        let tmp = setup_mail_project();
        reset_housekeeping_throttle(Some(tmp.path()));
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let writes = Arc::new(AtomicUsize::new(0));
        let mut reg = BTreeMap::new();
        reg.insert(
            "coop-slow".into(),
            RegisteredChannel {
                channel: Arc::new(CoopSlowWriter {
                    writes: Arc::clone(&writes),
                }),
                default_params: map_from(json!({ "ackTimeoutMs": 120 })),
                spool_cleaner: None,
            },
        );
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let term = args.get(1).map(String::as_str).unwrap_or("t1");
                HcResult {
                    status: 0,
                    out: live_claude_hc_json(term, "idle"),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["coop-slow".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let tick = run_courier_tick(&ctx);
        assert_ne!(tick.roles[0].outcome, "notified", "{tick:?}");
        // Wait 3 full seconds after timeout/cancel and prove 0 late writes!
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "cancelled channel MUST perform 0 writes even after waiting 3s"
        );
    }

    // 3. Stuck non-cooperative worker exceeding grace (1500ms): MUST NOT switch channel AND MUST NOT unlock!
    {
        struct StuckWorkerChannel {
            release: Arc<AtomicBool>,
        }
        impl MailChannel for StuckWorkerChannel {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "stuck-ch",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                let start = Instant::now();
                while !self.release.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(6) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                ChannelOutcome::failed("stuck-ch", "late_exit")
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }
        struct FallbackChannel {
            calls: Arc<AtomicUsize>,
        }
        impl MailChannel for FallbackChannel {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "fallback-ch",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                ChannelOutcome::delivered("fallback-ch", None)
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }

        let tmp = setup_mail_project();
        reset_housekeeping_throttle(Some(tmp.path()));
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let release = Arc::new(AtomicBool::new(false));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let unlock_calls = Arc::new(AtomicUsize::new(0));
        let unlock_c = Arc::clone(&unlock_calls);

        let mut reg = BTreeMap::new();
        reg.insert(
            "stuck-ch".into(),
            RegisteredChannel {
                channel: Arc::new(StuckWorkerChannel {
                    release: Arc::clone(&release),
                }),
                default_params: map_from(json!({ "ackTimeoutMs": 120 })),
                spool_cleaner: None,
            },
        );
        reg.insert(
            "fallback-ch".into(),
            RegisteredChannel {
                channel: Arc::new(FallbackChannel {
                    calls: Arc::clone(&fallback_calls),
                }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                if cmd == "label" && args.iter().any(|a| a.starts_with("codinghub.pty_lock=")) {
                    if args.iter().any(|a| a == "codinghub.pty_lock=") {
                        unlock_c.fetch_add(1, Ordering::SeqCst);
                    }
                    return HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    };
                }
                let term = args.get(1).map(String::as_str).unwrap_or("t1");
                HcResult {
                    status: 0,
                    out: live_claude_hc_json(term, "idle"),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["stuck-ch".into(), "fallback-ch".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let tick = run_courier_tick(&ctx);
        release.store(true, Ordering::Relaxed);
        assert_ne!(tick.roles[0].outcome, "notified", "{tick:?}");
        assert_eq!(
            fallback_calls.load(Ordering::SeqCst),
            0,
            "stuck worker past grace MUST NOT switch to fallback channel"
        );
        assert_eq!(
            unlock_calls.load(Ordering::SeqCst),
            0,
            "stuck worker past grace MUST NOT release pane lock"
        );
    }
}

#[test]
fn m1e_c1469_manual_send_manual_clear_and_placeholder_safety() {
    use codinghub_mail::flow::manual_send;
    use std::sync::atomic::AtomicBool;

    const T0: i64 = 1_700_520_000_000;

    // 1. `manual_send` accepts `holdReason == "manual_clear"` and delivers successfully!
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p = Map::new();
        p.insert("holdReason".into(), json!("manual_clear"));
        p.insert("holdSince".into(), json!(T0));
        transition_mail(tmp.path(), "supervisor", &id, p, None).unwrap();

        let delivered = Arc::new(AtomicUsize::new(0));
        struct OkChan(Arc<AtomicUsize>);
        impl MailChannel for OkChan {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "ok-ch",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                self.0.fetch_add(1, Ordering::SeqCst);
                ChannelOutcome::delivered("ok-ch", None)
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }
        let mut reg = BTreeMap::new();
        reg.insert(
            "ok-ch".into(),
            RegisteredChannel {
                channel: Arc::new(OkChan(Arc::clone(&delivered))),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    },
                    "read" => HcResult {
                        status: 0,
                        out: "──────────────\n❯ \n──────────────\n".into(),
                        err: String::new(),
                        error: None,
                    },
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["ok-ch".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = manual_send(&ctx, "t1", Some("supervisor"));
        assert!(res.ok, "manual_send must allow holdReason=manual_clear: {res:?}");
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
        let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
        assert!(rec["notifiedAt"].as_i64().unwrap_or(0) > 0);
    }

    // 2. Placeholder clear: user types new draft between outer read and locked re-read ->
    // `copy_mismatch` aborts with 0 clear keys!
    {
        let tmp = setup_mail_project();
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let read_count = Arc::new(AtomicUsize::new(0));
        let key_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&read_count);
        let kc = Arc::clone(&key_calls);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    },
                    "read" => {
                        let n = rc.fetch_add(1, Ordering::SeqCst);
                        // 1st read (pre-lock) + 2nd read (inside lock): placeholder;
                        // 3rd read (`action_copy`): text changed before stash -> `copy_mismatch`!
                        let text = if n <= 1 {
                            "──────────────\n❯ Try \"refactor utils\"\n──────────────\n"
                        } else {
                            "──────────────\n❯ Try \"different suggestion\"\n──────────────\n"
                        };
                        HcResult {
                            status: 0,
                            out: text.into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    "keys" => {
                        kc.fetch_add(1, Ordering::SeqCst);
                        HcResult {
                            status: 0,
                            out: "ok".into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = manual_send(&ctx, "t1", Some("supervisor"));
        assert!(!res.ok, "copy_mismatch must abort manual_send: {res:?}");
        assert_eq!(
            res.state.as_deref(),
            Some("copy_mismatch"),
            "test must genuinely hit copy_mismatch branch, not draft: {res:?}"
        );
        assert_eq!(
            key_calls.load(Ordering::SeqCst),
            0,
            "copy_mismatch MUST NOT send any clear keys"
        );
    }

    // 3. Placeholder clear: continuous single lock from clear -> deliver -> restore!
    {
        let tmp = setup_mail_project();
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let lock_acquires = Arc::new(AtomicUsize::new(0));
        let la = Arc::clone(&lock_acquires);
        let cleared = Arc::new(AtomicBool::new(false));
        let cl_r = Arc::clone(&cleared);
        let cl_k = Arc::clone(&cleared);

        struct OneLockChan;
        impl MailChannel for OneLockChan {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "one-lock-ch",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                ChannelOutcome::delivered("one-lock-ch", None)
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }
        let mut reg = BTreeMap::new();
        reg.insert(
            "one-lock-ch".into(),
            RegisteredChannel {
                channel: Arc::new(OneLockChan),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    },
                    "read" => {
                        let text = if cl_r.load(Ordering::SeqCst) {
                            "──────────────\n❯ \n──────────────\n"
                        } else {
                            "──────────────\n❯ Try \"refactor utils\"\n──────────────\n"
                        };
                        HcResult {
                            status: 0,
                            out: text.into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    "keys" => {
                        cl_k.store(true, Ordering::SeqCst);
                        HcResult {
                            status: 0,
                            out: "ok".into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    "label" => {
                        if args
                            .iter()
                            .any(|a| a.starts_with("codinghub.pty_lock=") && a != "codinghub.pty_lock=")
                        {
                            la.fetch_add(1, Ordering::SeqCst);
                        }
                        HcResult {
                            status: 0,
                            out: "ok".into(),
                            err: String::new(),
                            error: None,
                        }
                    }
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["one-lock-ch".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = manual_send(&ctx, "t1", Some("supervisor"));
        assert!(res.ok, "manual_send placeholder clear must succeed: {res:?}");
        assert_eq!(
            lock_acquires.load(Ordering::SeqCst),
            1,
            "placeholder clear -> deliver -> restore must run inside ONE continuous lock"
        );
    }
}

#[test]
fn m1e_c1469_editor_busy_and_idle_probe_total_timeout_stale_busy() {
    use codinghub_mail::channels::{editor::EditorChannel, watch};
    use std::time::{Duration, Instant};

    const T0: i64 = 1_700_530_000_000;

    // 1. `editor` busy check reads `status_hint` (populated by flow.rs from `hc get`)
    {
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello");
        ctx.terminal = Some("t1".into());
        ctx.status_hint = Some("busy".into());
        let ch = EditorChannel::new();
        let out = ch.deliver(&ctx);
        assert!(
            !out.delivered && out.reason.as_deref() == Some("editor_busy_unsupported"),
            "editor deliver must return editor_busy_unsupported when status_hint is busy: {out:?}"
        );
    }

    // 2. Idle probe uses ONE total timeout across all channels (MAIL_IDLE_PROBE_TIMEOUT_MS=180)
    // and returns `idle: None` WITHOUT `hc_status` fallback (even if hc reports `idle`).
    {
        struct SlowIdleChan {
            name: &'static str,
            deliver_calls: Arc<AtomicUsize>,
        }
        impl MailChannel for SlowIdleChan {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: self.name,
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                self.deliver_calls.fetch_add(1, Ordering::SeqCst);
                ChannelOutcome::delivered(self.name, None)
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                std::thread::sleep(Duration::from_millis(500));
                Some(true)
            }
        }

        let tmp = setup_mail_project();
        reset_housekeeping_throttle(Some(tmp.path()));
        // Pre-seed 1 already-notified unread letter so notification_window_needs_idle triggers probe_recipient_idle!
        let id_prev = enqueue_one(tmp.path(), "supervisor", T0 - 120_000);
        let mut p_prev = Map::new();
        p_prev.insert("notifiedAt".into(), json!(T0 - 130_000));
        transition_mail(tmp.path(), "supervisor", &id_prev, p_prev, None).unwrap();
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let deliver_calls = Arc::new(AtomicUsize::new(0));
        let mut reg = BTreeMap::new();
        reg.insert(
            "slow-a".into(),
            RegisteredChannel {
                channel: Arc::new(SlowIdleChan {
                    name: "slow-a",
                    deliver_calls: Arc::clone(&deliver_calls),
                }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        reg.insert(
            "slow-b".into(),
            RegisteredChannel {
                channel: Arc::new(SlowIdleChan {
                    name: "slow-b",
                    deliver_calls: Arc::clone(&deliver_calls),
                }),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let mut env = HashMap::new();
        env.insert("MAIL_IDLE_PROBE_TIMEOUT_MS".into(), "180".into());
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let term = args.get(1).map(String::as_str).unwrap_or("t1");
                HcResult {
                    status: 0,
                    out: live_claude_hc_json(term, "idle"),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["slow-a".into(), "slow-b".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(env),
        });

        let started = Instant::now();
        let tick = run_courier_tick(&ctx);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "idle probe must share ONE 180ms total timeout across channels (elapsed={elapsed:?})"
        );
        assert_eq!(
            deliver_calls.load(Ordering::SeqCst),
            0,
            "idle probe total timeout MUST NOT fall back to hc_status=idle (tick={tick:?})"
        );
    }

    // 3. `watch` with stale heartbeat (`watch_heartbeat_stale`) is treated as BUSY (no fallback to next channel)
    {
        let tmp = setup_roster_with_member("coder", "agy", "t-agy", "");
        reset_housekeeping_throttle(Some(tmp.path()));
        // Pre-seed 1 already-notified unread letter so notification_window_needs_idle triggers probe_recipient_idle!
        let id_prev = enqueue_one(tmp.path(), "coder", T0 - 120_000);
        let mut p_prev = Map::new();
        p_prev.insert("notifiedAt".into(), json!(T0 - 130_000));
        transition_mail(tmp.path(), "coder", &id_prev, p_prev, None).unwrap();
        let _id = enqueue_one(tmp.path(), "coder", T0);

        let mut st_ctx = ChannelContext::new("agy", PayloadKind::MailNotify, "");
        st_ctx.project_root = Some(tmp.path().to_path_buf());
        st_ctx.seat = Some("coder".into());
        let st = watch::resolve_state(&st_ctx, &Map::new()).unwrap();
        fs::create_dir_all(&st.paths.dir).unwrap();
        // Live PID but stale heartbeat (10 minutes ago, anchored to T0)
        let stale_ts = T0 - 600_000;
        fs::write(
            &st.paths.state_path,
            json!({ "pid": std::process::id(), "heartbeatAt": stale_ts, "ts": stale_ts })
                .to_string(),
        )
        .unwrap();

        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let term = args.get(1).map(String::as_str).unwrap_or("t-agy");
                HcResult {
                    status: 0,
                    out: json!({
                        "name": term, "address": term, "state": "live", "agent": "agy",
                        "status": { "state": "idle", "app": "agy" }, "labels": {}
                    })
                    .to_string(),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(prod_env_with_engines()),
        });
        let tick = run_courier_tick(&ctx);
        assert_eq!(
            tick.roles[0].hold.as_deref(),
            Some("notified_unread"),
            "watch_heartbeat_stale MUST be treated as busy, not fall back to hc_status=idle (tick={tick:?})"
        );
    }
}

#[test]
fn m1e_c1469_deliver_system_now_immediate_returns_and_precedence() {
    use std::time::{Duration, Instant};

    const T0: i64 = 1_700_540_000_000;

    // 1. Existing enqueued letter (`enqueued_id: Some(...)`) on `rotating` returns
    // `hold: Some("rotating")` WITHOUT mutating disk (`apply_hold` not called).
    {
        let tmp = setup_mail_project();
        let existing_id = enqueue_one(tmp.path(), "supervisor", T0);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: json!({
                    "name": "t1", "state": "live", "agent": "claude",
                    "status": { "state": "idle", "app": "claude" },
                    "labels": { "codinghub.lifecycle": "rotating" }
                })
                .to_string(),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                msg_type: Some("task".into()),
                enqueued_id: Some(existing_id.clone()),
                await_ms: 0,
                ..Default::default()
            },
        );
        assert!(!res.ok);
        assert_eq!(res.hold.as_deref(), Some("rotating"));
        let rec = read_mail(tmp.path(), "supervisor", &existing_id).unwrap();
        assert!(
            rec.get("holdReason").is_none() || rec["holdReason"].is_null(),
            "enqueued_id rotating guard MUST NOT mutate letter on disk: {rec:?}"
        );
    }

    // 2. `dead` takes precedence over `notifiedAt > 0`
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p = Map::new();
        p.insert("notifiedAt".into(), json!(T0));
        p.insert("state".into(), json!("dead"));
        p.insert("deadReason".into(), json!("expired"));
        transition_mail(tmp.path(), "supervisor", &id, p, None).unwrap();

        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "idle"),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                enqueued_id: Some(id),
                await_ms: 0,
                ..Default::default()
            },
        );
        assert!(!res.ok, "dead status must take precedence over notifiedAt > 0: {res:?}");
        assert!(res.dead.is_some() || res.code.as_deref() == Some("dead"), "{res:?}");
    }

    // 3. `!active && !due` (recent lastNotifyAttemptAt within retry_wait_ms) returns `retry_wait` IMMEDIATELY without waiting `await_ms`
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p = Map::new();
        // Dead PID in attemptInFlight -> not active; lastNotifyAttemptAt 500ms ago (< retry_wait_ms) -> not due
        p.insert(
            "attemptInFlight".into(),
            json!({ "pid": 99_999_999, "at": T0, "channel": "pty" }),
        );
        p.insert("lastNotifyAttemptAt".into(), json!(T0 + 500));
        transition_mail(tmp.path(), "supervisor", &id, p, None).unwrap();

        let clock = Arc::new(AtomicUsize::new(0));
        let clock_c = Arc::clone(&clock);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "idle"),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || {
                T0 + 1_000 + (clock_c.fetch_add(1, Ordering::SeqCst) as i64)
            })),
            sleep: Some(Arc::new(|ms| std::thread::sleep(Duration::from_millis(ms)))),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let started = Instant::now();
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                enqueued_id: Some(id),
                await_ms: 5_000,
                ..Default::default()
            },
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "!active && !due must return retry_wait immediately without waiting await_ms"
        );
        assert!(!res.ok);
        assert_eq!(res.hold.as_deref(), Some("retry_wait"), "{res:?}");
    }

    // 4. Gate hold (`blocked`) applies hold and returns IMMEDIATELY without waiting `await_ms`
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "blocked"),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|ms| std::thread::sleep(Duration::from_millis(ms)))),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let started = Instant::now();
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                enqueued_id: Some(id.clone()),
                await_ms: 5_000,
                ..Default::default()
            },
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "gate hold must return immediately without looping await_ms"
        );
        assert!(!res.ok);
        assert_eq!(res.hold.as_deref(), Some("blocked"), "{res:?}");
        let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
        assert_eq!(rec["holdReason"], "blocked");
    }
}

#[test]
fn m1e_c1469_unlock_retry_panic_catch_urgent_rest_and_recover() {
    use codinghub_mail::channels::pty::{PaneLockBackend, PaneLockSession};
    use codinghub_mail::flow::{manual_send, recover_in_flight};

    const T0: i64 = 1_700_550_000_000;

    // 1. `PaneLockSession::try_unlock` returns Err on failure and does NOT set unlocked=true, so retry actually retries!
    {
        use codinghub_mail::channels::pty::TerminalInfoLite;

        struct FlakyUnlockBackend {
            release_attempts: Arc<AtomicUsize>,
        }
        impl PaneLockBackend for FlakyUnlockBackend {
            fn terminal_info(&self, _ctx: &ChannelContext, _term: &str) -> Option<TerminalInfoLite> {
                Some(TerminalInfoLite {
                    present: true,
                    state: "live".into(),
                    blocked: false,
                    labels: Map::new(),
                })
            }
            fn acquire_deliver_lock(
                &self,
                _ctx: &ChannelContext,
                _role: &str,
            ) -> Result<String, String> {
                Ok("tok-1".into())
            }
            fn renew_deliver_lock(
                &self,
                _ctx: &ChannelContext,
                _role: &str,
                _token: Option<&str>,
                _last_renew: &mut i64,
                _now: i64,
            ) {
            }
            fn release_deliver_lock(
                &self,
                ctx: &ChannelContext,
                role: &str,
                token: Option<&str>,
            ) {
                let _ = self.try_release_deliver_lock(ctx, role, token);
            }
            fn try_release_deliver_lock(
                &self,
                _ctx: &ChannelContext,
                _role: &str,
                _token: Option<&str>,
            ) -> Result<(), String> {
                let n = self.release_attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err("transient_unlock_err".into())
                } else {
                    Ok(())
                }
            }
            fn acquire_pty_lock(
                &self,
                _ctx: &ChannelContext,
                _term: &str,
                _reason: &str,
                _message: &str,
                _ttl_ms: i64,
            ) -> bool {
                true
            }
            fn release_pty_lock(&self, _ctx: &ChannelContext, _term: &str) {}
            fn clear_ttl_label(&self, _ctx: &ChannelContext, _term: &str) {}
            fn set_phase_labels(&self, _ctx: &ChannelContext, _term: &str, _phase: &str, _ts: i64) {}
            fn gate_set_phase(&self, _role: &str, _phase: &str, _ts: i64) {}
            fn saw_typed_input(&self, _term: &str, _since_ms: i64) -> bool {
                false
            }
            fn is_circuit_open(&self, _ctx: &ChannelContext, _term: &str) -> bool {
                false
            }
            fn rotating_state(
                &self,
                _ctx: &ChannelContext,
                _role: &str,
                _labels: &Map<String, Value>,
            ) -> Option<String> {
                None
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let backend = FlakyUnlockBackend {
            release_attempts: Arc::clone(&attempts),
        };
        let lock_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
        let mut sess = PaneLockSession::new(&backend, "supervisor", "t1", "mail", "test", false);
        assert!(sess.claim(&lock_ctx).is_ok());
        assert!(
            sess.try_unlock(&lock_ctx, true).is_err(),
            "first try_unlock must return Err"
        );
        assert!(
            sess.try_unlock(&lock_ctx, true).is_ok(),
            "second try_unlock must retry and succeed"
        );
        assert!(
            sess.try_unlock(&lock_ctx, true).is_ok(),
            "third try_unlock is a no-op once unlocked"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    // 2. Panic inside channel `deliver` is caught cleanly in `deliver_system_now` and `manual_send`
    {
        struct PanicChannel;
        impl MailChannel for PanicChannel {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "panic-ch",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                panic!("simulated_channel_panic");
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }

        let tmp = setup_mail_project();
        let _id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut reg = BTreeMap::new();
        reg.insert(
            "panic-ch".into(),
            RegisteredChannel {
                channel: Arc::new(PanicChannel),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    },
                    "read" => HcResult {
                        status: 0,
                        out: "──────────────\n❯ \n──────────────\n".into(),
                        err: String::new(),
                        error: None,
                    },
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["panic-ch".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });

        let sys_res = deliver_system_now(
            &ctx,
            "supervisor",
            "ping",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                await_ms: 0,
                ..Default::default()
            },
        );
        assert!(!sys_res.ok, "panic in deliver_system_now must be caught cleanly");
        let man_res = manual_send(&ctx, "t1", Some("supervisor"));
        assert!(!man_res.ok, "panic in manual_send must be caught cleanly");
    }

    // 3. `deliver_urgent_bypass`: when window is closed (`notified_unread`), delivers urgent letter
    // AND still calls `note_transient_hold` on remaining non-urgent letters
    {
        let tmp = setup_mail_project();
        reset_housekeeping_throttle(Some(tmp.path()));
        // Pre-seed 1 already-notified unread letter so window is closed (`notified_unread`)
        let id_prev = enqueue_one(tmp.path(), "supervisor", T0 - 5_000);
        let mut p_prev = Map::new();
        p_prev.insert("notifiedAt".into(), json!(T0 - 4_000));
        transition_mail(tmp.path(), "supervisor", &id_prev, p_prev, None).unwrap();

        let id_normal = enqueue_one(tmp.path(), "supervisor", T0);
        let id_urgent = enqueue_one(tmp.path(), "supervisor", T0 + 1);
        let mut p_u = Map::new();
        p_u.insert("urgent".into(), json!(true));
        transition_mail(tmp.path(), "supervisor", &id_urgent, p_u, None).unwrap();

        struct UrgentChan;
        impl MailChannel for UrgentChan {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "urgent-ch",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                ChannelOutcome::delivered("urgent-ch", None)
            }
            fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
                Some(true)
            }
        }
        let mut reg = BTreeMap::new();
        reg.insert(
            "urgent-ch".into(),
            RegisteredChannel {
                channel: Arc::new(UrgentChan),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let term = args.get(1).map(String::as_str).unwrap_or("t1");
                HcResult {
                    status: 0,
                    out: live_claude_hc_json(term, "idle"),
                    err: String::new(),
                    error: None,
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["urgent-ch".into()],
                    retry_wait_ms: 50,
                    max_fail_rounds: 1,
                    ..Default::default()
                })
            })),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let tick = run_courier_tick(&ctx);
        assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
        let rec_u = read_mail(tmp.path(), "supervisor", &id_urgent).unwrap();
        assert!(rec_u["notifiedAt"].as_i64().unwrap_or(0) > 0);
        let rec_n = read_mail(tmp.path(), "supervisor", &id_normal).unwrap();
        assert_eq!(
            rec_n["holdReason"], "notified_unread",
            "remaining non-urgent letter must still receive note_transient_hold(notified_unread)"
        );
    }

    // 4. `recover_in_flight` succeeds and marks confirmed in-flight letter as notified
    {
        let tmp = setup_mail_project();
        let now_real = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let id = enqueue_one(tmp.path(), "supervisor", now_real);
        let mut p = Map::new();
        p.insert("state".into(), json!("sending"));
        p.insert("notificationId".into(), json!("nid-rec-1"));
        p.insert(
            "attemptInFlight".into(),
            json!({
                "pid": 99_999_999,
                "at": now_real,
                "channel": "pty",
                "notificationId": "nid-rec-1",
                "payload": format!("你有新信 {id} 〔通知 nid-rec-1〕")
            }),
        );
        transition_mail(tmp.path(), "supervisor", &id, p, None).unwrap();

        let history_with_id = json!({
            "text": format!("❯ 你有新信 {id} 〔通知 nid-rec-1〕\n✓ done\n{}", render_pty_box("")),
            "complete": true
        })
        .to_string();
        let current_empty_box = json!({
            "text": render_pty_box(""),
            "complete": true
        })
        .to_string();
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                match cmd {
                    "get" => HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    },
                    "read" => HcResult {
                        status: 0,
                        out: if args.iter().any(|a| a == "--lines") {
                            history_with_id.clone()
                        } else {
                            current_empty_box.clone()
                        },
                        err: String::new(),
                        error: None,
                    },
                    _ => HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    },
                }
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || now_real + 900_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let report = recover_in_flight(&ctx);
        assert!(
            !report.notified.is_empty(),
            "recover_in_flight must confirm & recover in-flight letter seen on screen: {report:?}"
        );
        let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
        assert!(rec["notifiedAt"].as_i64().unwrap_or(0) > 0);
        assert!(rec.get("attemptInFlight").is_none() || rec["attemptInFlight"].is_null());
    }
}

// ============================================================================
// C1492 regression suite (§一 – §五)
// ============================================================================

#[test]
fn m1e_c1492_s1_1_manual_send_thread_stuck_abandons_lock_and_keeps_stash() {
    use codinghub_mail::steps::lock::read_deliver_lock;
    use codinghub_mail::steps::stash::list_stashes;
    use std::time::Duration;

    const T0: i64 = 1_700_600_000_000;
    let tmp = setup_mail_project();
    let _id = enqueue_one(tmp.path(), "supervisor", T0);

    let cleared = Arc::new(AtomicBool::new(false));
    let cleared_r = Arc::clone(&cleared);
    let cleared_k = Arc::clone(&cleared);
    let paste_calls = Arc::new(AtomicUsize::new(0));
    let paste_c = Arc::clone(&paste_calls);
    let unlock_label_calls = Arc::new(AtomicUsize::new(0));
    let unlock_c = Arc::clone(&unlock_label_calls);

    struct StuckDeliverChan;
    impl MailChannel for StuckDeliverChan {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "stuck-ch",
                needs: &[],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
            // Ignore cancellation and sleep past ackTimeoutMs (50ms) + CANCEL_JOIN_GRACE_MS (1500ms)
            std::thread::sleep(Duration::from_millis(2_000));
            ChannelOutcome::delivered("stuck-ch", None)
        }
    }

    let mut reg = BTreeMap::new();
    let mut stuck_params = Map::new();
    stuck_params.insert("ackTimeoutMs".into(), json!(50));
    reg.insert(
        "stuck-ch".into(),
        RegisteredChannel {
            channel: Arc::new(StuckDeliverChan),
            default_params: stuck_params,
            spool_cleaner: None,
        },
    );

    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => HcResult {
                    status: 0,
                    out: live_claude_hc_json("t1", "idle"),
                    err: String::new(),
                    error: None,
                },
                "read" => {
                    // Placeholder before clear -> promotes to stash (not placeholder_dropped)
                    // because it changes on clear and then becomes ready.
                    let text = if cleared_r.load(Ordering::SeqCst) {
                        "──────────────\n❯ \n──────────────\n"
                    } else {
                        "──────────────\n❯ Try \"real user draft\"\n──────────────\n"
                    };
                    HcResult {
                        status: 0,
                        out: text.into(),
                        err: String::new(),
                        error: None,
                    }
                }
                "keys" => {
                    cleared_k.store(true, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                "label" => {
                    if args.iter().any(|a| a.starts_with("--del") || a == "--rm") {
                        unlock_c.fetch_add(1, Ordering::SeqCst);
                    }
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        })),
        hc_timeout_ms: Some(1_000),
        hc_write_timeout_ms: Some(1_000),
        log: None,
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        paste: Some(Arc::new(move |_term: &str, _text: &str| {
            paste_c.fetch_add(1, Ordering::SeqCst);
            PasteOutcome {
                ok: true,
                skipped: false,
                reason: None,
                error: None,
                bytes: 1,
                cols: 120,
                rows: 36,
            }
        })),
        now: Some(Arc::new(move || T0 + 1_000)),
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["stuck-ch".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    });

    let res = manual_send(&ctx, "t1", Some("supervisor"));
    assert!(!res.ok, "thread_stuck must fail manual_send: {res:?}");
    assert!(
        res.error
            .as_deref()
            .is_some_and(|e| e.contains("thread_stuck")),
        "manual_send error must state thread_stuck reason: {res:?}"
    );
    assert_eq!(
        paste_calls.load(Ordering::SeqCst),
        0,
        "manual_send MUST NOT paste draft back while worker thread is stuck"
    );
    assert!(
        read_deliver_lock(tmp.path(), "supervisor").is_some(),
        "manual_send MUST abandon lock (keep deliver lock) on thread_stuck"
    );
    assert_eq!(
        unlock_label_calls.load(Ordering::SeqCst),
        0,
        "manual_send MUST NOT release PTY lock labels on thread_stuck"
    );
    let stashes = list_stashes(tmp.path(), "supervisor");
    assert!(
        stashes
            .iter()
            .any(|s| s.meta.state == "pending_restore"),
        "promoted stash must remain on disk marked pending_restore: {stashes:?}"
    );
}

#[test]
fn m1e_c1492_s1_2_probe_timeout_switches_channel_without_abandoning_lock() {
    use std::time::Duration;

    struct SlowProbeChan;
    impl MailChannel for SlowProbeChan {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "slow-probe",
                needs: &[],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            // Sleep past probe_timeout (50ms) + CANCEL_JOIN_GRACE_MS (1500ms)
            std::thread::sleep(Duration::from_millis(2_000));
            ChannelProbe::available()
        }
        fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
            ChannelOutcome::failed("slow-probe", "should_not_deliver")
        }
    }

    let ok_chan = Arc::new(MockChannel::new("fallback-ok", &[], true, "queued", ""));
    let mut registry = BTreeMap::new();
    let mut slow_params = Map::new();
    slow_params.insert("ackTimeoutMs".into(), json!(50));
    registry.insert(
        "slow-probe".into(),
        RegisteredChannel {
            channel: Arc::new(SlowProbeChan),
            default_params: slow_params,
            spool_cleaner: None,
        },
    );
    registry.insert(
        "fallback-ok".into(),
        RegisteredChannel {
            channel: ok_chan,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let cfg = EngineMailConfig {
        channels: vec!["slow-probe".into(), "fallback-ok".into()],
        retry_wait_ms: 10,
        max_fail_rounds: 1,
        ..Default::default()
    };
    let ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello");
    let mut locks = 0usize;
    let mut unlocks = 0usize;
    let mut lock_fn = || -> Result<(), String> {
        locks += 1;
        Ok(())
    };
    let mut unlock_fn = || -> Result<(), String> {
        unlocks += 1;
        Ok(())
    };
    let mut hooks = UnifiedLockHooks {
        lock: &mut lock_fn,
        unlock: &mut unlock_fn,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: None,
    };

    let res = deliver_with_unified_lock(&ctx, &cfg, &registry, &[], &mut hooks);
    assert_eq!(res.outcome, "queued", "must fall through to fallback-ok: {res:?}");
    assert_eq!(res.channel.as_deref(), Some("fallback-ok"));
    assert_eq!(locks, 1);
    assert_eq!(unlocks, 1, "probe timeout MUST NOT abandon lock");
    assert_eq!(res.attempts.len(), 2);
    assert_eq!(res.attempts[0].phase, "probe");
    assert_eq!(res.attempts[0].outcome, AttemptOutcome::Rejected);
    assert_eq!(res.attempts[0].reason.as_deref(), Some("probe_timeout"));
}

#[test]
fn m1e_c1492_s1_3_multi_round_stops_immediately_on_thread_stuck() {
    use std::time::Duration;

    const T0: i64 = 1_700_601_000_000;
    let tmp = setup_mail_project();
    let id = enqueue_one(tmp.path(), "supervisor", T0);

    struct StuckRoundChan;
    impl MailChannel for StuckRoundChan {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "stuck-round",
                needs: &[],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
            std::thread::sleep(Duration::from_millis(2_000));
            ChannelOutcome::delivered("stuck-round", None)
        }
    }

    let mut registry = BTreeMap::new();
    let mut params = Map::new();
    params.insert("ackTimeoutMs".into(), json!(50));
    registry.insert(
        "stuck-round".into(),
        RegisteredChannel {
            channel: Arc::new(StuckRoundChan),
            default_params: params,
            spool_cleaner: None,
        },
    );
    let cfg = EngineMailConfig {
        channels: vec!["stuck-round".into()],
        retry_wait_ms: 50,
        max_fail_rounds: 3,
        ..Default::default()
    };
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify");
    ctx.seat = Some("supervisor".into());
    ctx.mail_ids = vec![id];

    let mut locks = 0usize;
    let mut unlocks = 0usize;
    let mut sleeps = Vec::<u64>::new();
    let mut lock_fn = || -> Result<(), String> {
        locks += 1;
        Ok(())
    };
    let mut unlock_fn = || -> Result<(), String> {
        unlocks += 1;
        Ok(())
    };
    let mut sleep_fn = |ms: u64| sleeps.push(ms);
    let mut hooks = UnifiedLockHooks {
        lock: &mut lock_fn,
        unlock: &mut unlock_fn,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: Some(&mut sleep_fn),
    };
    let opts = UnifiedRoundsOpts {
        root: Some(tmp.path()),
        role: "supervisor",
        raw_command_channels: &[],
        single_round: false,
        now_ms: Some(T0 + 1_000),
    };
    let res = run_unified_delivery_rounds(&ctx, &cfg, &registry, &opts, &mut hooks);
    assert_eq!(res.rounds, 1, "multi-round loop must stop immediately on thread_stuck: {res:?}");
    assert_eq!(locks, 1);
    assert_eq!(unlocks, 0, "lock must stay abandoned on thread_stuck");
    assert!(sleeps.is_empty(), "must not sleep for retry after thread_stuck");
    assert!(
        res.reason
            .as_deref()
            .is_some_and(|r| r.contains("thread_stuck")),
        "{res:?}"
    );
}

#[test]
fn m1e_c1492_s2_1_real_editor_channel_cancel_before_submit_and_restore() {
    use codinghub_mail::channels::editor::{EditorChannel, EditorTerminal, EnvCheck, KeyResult};
    use std::os::unix::fs::PermissionsExt;

    fn make_wrapper(dir: &Path) -> PathBuf {
        let p = dir.join("editor-wrapper.sh");
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn write_replace_ack(editor_dir: &Path, id: &str, draft_bytes: i64) {
        fs::create_dir_all(editor_dir).unwrap();
        let line = json!({
            "id": id,
            "op": "replace",
            "ok": true,
            "draftBytes": draft_bytes
        })
        .to_string();
        fs::write(editor_dir.join("ack.jsonl"), format!("{line}\n")).unwrap();
    }

    // Sub-case A: cancel set after replace ack, before submit Enter -> Enter NEVER sent
    {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = make_wrapper(tmp.path());
        let editor_dir = tmp.path().join("ed");
        let cancel = Arc::new(AtomicBool::new(false));
        let sent_keys = Arc::new(Mutex::new(Vec::<String>::new()));

        struct CancelBeforeSubmitTerm {
            editor_dir: PathBuf,
            id: String,
            cancel: Arc<AtomicBool>,
            sent_keys: Arc<Mutex<Vec<String>>>,
        }
        impl EditorTerminal for CancelBeforeSubmitTerm {
            fn send_keys(&self, _ctx: &ChannelContext, key: &str) -> KeyResult {
                self.sent_keys.lock().unwrap().push(key.to_string());
                if key == "C-g" {
                    write_replace_ack(&self.editor_dir, &self.id, 12);
                    // Flip cancel immediately after replace ack, BEFORE submit Enter!
                    self.cancel.store(true, Ordering::SeqCst);
                }
                KeyResult {
                    ok: true,
                    reason: None,
                }
            }
            fn read_screen_text(&self, _ctx: &ChannelContext) -> Option<String> {
                None
            }
            fn locate(
                &self,
                _ctx: &ChannelContext,
                _screen: &str,
            ) -> Option<codinghub_mail::input::lib::LocateResult> {
                None
            }
            fn can_verify(&self, _ctx: &ChannelContext) -> bool {
                false
            }
            fn check_editor_env(&self, _ctx: &ChannelContext, _wrapper: &Path) -> EnvCheck {
                EnvCheck::Ok { checked: true }
            }
        }

        let ch = EditorChannel::with_terminal(Arc::new(CancelBeforeSubmitTerm {
            editor_dir: editor_dir.clone(),
            id: "L-ed-1".into(),
            cancel: Arc::clone(&cancel),
            sent_keys: Arc::clone(&sent_keys),
        }));
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello mail");
        ctx.seat = Some("supervisor".into());
        ctx.letter_id = Some("L-ed-1".into());
        ctx.cancel = Some(cancel);
        ctx.params.insert("enabled".into(), json!(true));
        ctx.params
            .insert("assetPath".into(), json!(wrapper.display().to_string()));
        ctx.params
            .insert("editorDir".into(), json!(editor_dir.display().to_string()));
        ctx.params.insert("hotkey".into(), json!("C-g"));
        ctx.params.insert("submitKey".into(), json!("Enter"));

        let out = ch.deliver(&ctx);
        assert!(!out.ok && !out.delivered, "must abort before submit: {out:?}");
        assert_eq!(out.reason.as_deref(), Some("cancelled"));
        let keys = sent_keys.lock().unwrap().clone();
        assert_eq!(
            keys,
            vec!["C-g".to_string()],
            "submit Enter MUST NOT be sent after cancel: {keys:?}"
        );
    }

    // Sub-case B: cancel set right after submit Enter (before restore file write) ->
    // restore command file NOT written, restore hotkey NOT sent, outcome still delivered
    {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = make_wrapper(tmp.path());
        let editor_dir = tmp.path().join("ed");
        let cancel = Arc::new(AtomicBool::new(false));
        let sent_keys = Arc::new(Mutex::new(Vec::<String>::new()));

        struct CancelBeforeRestoreTerm {
            editor_dir: PathBuf,
            id: String,
            cancel: Arc<AtomicBool>,
            sent_keys: Arc<Mutex<Vec<String>>>,
        }
        impl EditorTerminal for CancelBeforeRestoreTerm {
            fn send_keys(&self, _ctx: &ChannelContext, key: &str) -> KeyResult {
                self.sent_keys.lock().unwrap().push(key.to_string());
                if key == "C-g" {
                    write_replace_ack(&self.editor_dir, &self.id, 24);
                } else if key == "Enter" {
                    // Cancel right after submit, before restore file/hotkey!
                    self.cancel.store(true, Ordering::SeqCst);
                }
                KeyResult {
                    ok: true,
                    reason: None,
                }
            }
            fn read_screen_text(&self, _ctx: &ChannelContext) -> Option<String> {
                None
            }
            fn locate(
                &self,
                _ctx: &ChannelContext,
                _screen: &str,
            ) -> Option<codinghub_mail::input::lib::LocateResult> {
                None
            }
            fn can_verify(&self, _ctx: &ChannelContext) -> bool {
                false
            }
            fn check_editor_env(&self, _ctx: &ChannelContext, _wrapper: &Path) -> EnvCheck {
                EnvCheck::Ok { checked: true }
            }
        }

        let ch = EditorChannel::with_terminal(Arc::new(CancelBeforeRestoreTerm {
            editor_dir: editor_dir.clone(),
            id: "L-ed-2".into(),
            cancel: Arc::clone(&cancel),
            sent_keys: Arc::clone(&sent_keys),
        }));
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello mail");
        ctx.seat = Some("supervisor".into());
        ctx.letter_id = Some("L-ed-2".into());
        ctx.cancel = Some(cancel);
        ctx.params.insert("enabled".into(), json!(true));
        ctx.params
            .insert("assetPath".into(), json!(wrapper.display().to_string()));
        ctx.params
            .insert("editorDir".into(), json!(editor_dir.display().to_string()));
        ctx.params.insert("hotkey".into(), json!("C-g"));
        ctx.params.insert("submitKey".into(), json!("Enter"));

        let out = ch.deliver(&ctx);
        assert!(out.delivered, "mail was already submitted so delivered=true: {out:?}");
        assert_eq!(
            out.ack
                .as_ref()
                .and_then(|a| a.get("restoreError"))
                .and_then(Value::as_str),
            Some("cancelled")
        );
        let keys = sent_keys.lock().unwrap().clone();
        assert_eq!(
            keys,
            vec!["C-g".to_string(), "Enter".to_string()],
            "restore hotkey MUST NOT be sent after cancel: {keys:?}"
        );
        // Verify restore command was NOT written to cmd.json
        if let Ok(raw) = fs::read_to_string(editor_dir.join("cmd.json")) {
            assert!(
                !raw.contains("\"restore\""),
                "restore command file MUST NOT be written after cancel: {raw}"
            );
        }
    }
}

struct FnHcRunner<F>(F);
impl<F: Fn(&[String], u64) -> HcResult + Send + Sync> codinghub_mail::pty_lock::HcRunner
    for FnHcRunner<F>
{
    fn hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        (self.0)(args, timeout_ms)
    }
}

#[test]
fn m1e_c1492_s2_2_real_pty_channel_cancel_before_hc_writes_clear_paste_enter() {
    use codinghub_mail::channels::pty::{MailRuntimeHooks, PtyChannel};

    fn make_pty_channel() -> PtyChannel {
        let hooks = MailRuntimeHooks::new(
            Arc::new(|_| false),
            Arc::new(|_, _, _| None),
            Arc::new(|_, _| false),
            Arc::new(|_, _| None),
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_, _, _| {}),
        );
        PtyChannel::new(hooks)
    }

    // Sub-case A: cancel flips during action_clear's screen read -> 0 clear keys sent!
    {
        let tmp = setup_mail_project();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_h = Arc::clone(&cancel);
        let key_calls = Arc::new(AtomicUsize::new(0));
        let kc = Arc::clone(&key_calls);
        let read_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&read_calls);

        let ch = make_pty_channel();
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify text");
        ctx.project_root = Some(tmp.path().to_path_buf());
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t1".into());
        ctx.letter_id = Some("L-pty-a".into());
        ctx.cancel = Some(cancel);
        ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => HcResult {
                    status: 0,
                    out: live_claude_hc_json("t1", "idle"),
                    err: String::new(),
                    error: None,
                },
                "read" => {
                    let n = rc.fetch_add(1, Ordering::SeqCst);
                    // 1st read: outer locate sees draft; 2nd read: inside action_clear -> cancel!
                    if n >= 1 {
                        cancel_h.store(true, Ordering::SeqCst);
                    }
                    HcResult {
                        status: 0,
                        out: render_pty_box("existing user draft"),
                        err: String::new(),
                        error: None,
                    }
                }
                "keys" => {
                    kc.fetch_add(1, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        }))));

        let out = ch.deliver(&ctx);
        assert!(!out.ok && !out.delivered, "{out:?}");
        assert_eq!(
            key_calls.load(Ordering::SeqCst),
            0,
            "action_clear MUST NOT send keys when cancelled during screen read"
        );
    }

    // Sub-case B: cancel flips during action_paste's screen read -> 0 paste-no-enter sent!
    {
        let tmp = setup_mail_project();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_h = Arc::clone(&cancel);
        let paste_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&paste_calls);
        let read_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&read_calls);

        let ch = make_pty_channel();
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify text");
        ctx.project_root = Some(tmp.path().to_path_buf());
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t1".into());
        ctx.letter_id = Some("L-pty-b".into());
        ctx.cancel = Some(cancel);
        ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => HcResult {
                    status: 0,
                    out: live_claude_hc_json("t1", "idle"),
                    err: String::new(),
                    error: None,
                },
                "read" => {
                    let n = rc.fetch_add(1, Ordering::SeqCst);
                    // 1st read: outer locate sees ready; 2nd read: inside action_paste -> cancel!
                    if n >= 1 {
                        cancel_h.store(true, Ordering::SeqCst);
                    }
                    HcResult {
                        status: 0,
                        out: render_pty_box(""),
                        err: String::new(),
                        error: None,
                    }
                }
                "paste-no-enter" => {
                    pc.fetch_add(1, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        }))));

        let out = ch.deliver(&ctx);
        assert!(!out.ok && !out.delivered, "{out:?}");
        assert_eq!(out.reason.as_deref(), Some("cancelled"));
        assert_eq!(
            paste_calls.load(Ordering::SeqCst),
            0,
            "action_paste MUST NOT paste when cancelled during screen read"
        );
    }

    // Sub-case C: cancel flips during action_submit's status read right before Enter -> 0 Enter keys sent!
    {
        let tmp = setup_mail_project();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_h = Arc::clone(&cancel);
        let pasted = Arc::new(AtomicBool::new(false));
        let pasted_p = Arc::clone(&pasted);
        let pasted_r = Arc::clone(&pasted);
        let pasted_g = Arc::clone(&pasted);
        let pasted_k = Arc::clone(&pasted);
        let enter_calls = Arc::new(AtomicUsize::new(0));
        let ec = Arc::clone(&enter_calls);
        let post_paste_gets = Arc::new(AtomicUsize::new(0));
        let ppg = Arc::clone(&post_paste_gets);

        let ch = make_pty_channel();
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify text");
        ctx.project_root = Some(tmp.path().to_path_buf());
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t1".into());
        ctx.letter_id = Some("L-pty-c".into());
        ctx.cancel = Some(cancel);
        ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => {
                    if pasted_g.load(Ordering::SeqCst) {
                        // 1st post-paste get: paste verify; 2nd: submit verify; 3rd: action_status right before Enter!
                        let n = ppg.fetch_add(1, Ordering::SeqCst);
                        if n >= 2 {
                            cancel_h.store(true, Ordering::SeqCst);
                        }
                    }
                    HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    }
                }
                "read" => {
                    let body = if pasted_r.load(Ordering::SeqCst) {
                        "notify text"
                    } else {
                        ""
                    };
                    HcResult {
                        status: 0,
                        out: render_pty_box(body),
                        err: String::new(),
                        error: None,
                    }
                }
                "paste-no-enter" => {
                    pasted_p.store(true, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                "keys" => {
                    if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                        ec.fetch_add(1, Ordering::SeqCst);
                    } else {
                        // Scrub clear keys succeed and empty the box
                        pasted_k.store(false, Ordering::SeqCst);
                    }
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        }))));

        let out = ch.deliver(&ctx);
        assert!(!out.ok && !out.delivered, "{out:?}");
        assert!(!out.uncertain, "successful scrub after cancel before Enter must be retryable: {out:?}");
        assert_eq!(
            enter_calls.load(Ordering::SeqCst),
            0,
            "action_submit MUST NOT send Enter when cancelled during pre-Enter status read"
        );
    }
}

#[test]
fn m1e_c1492_s2_3_real_pty_channel_pasted_then_cancelled_before_enter_scrub_and_raw() {
    use codinghub_mail::channels::pty::{MailRuntimeHooks, PtyChannel};

    fn make_pty_channel() -> PtyChannel {
        let hooks = MailRuntimeHooks::new(
            Arc::new(|_| false),
            Arc::new(|_, _, _| None),
            Arc::new(|_, _| false),
            Arc::new(|_, _| None),
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_, _, _| {}),
        );
        PtyChannel::new(hooks)
    }

    // Sub-case A: MailNotify pasted -> cancelled before Enter -> scrub FAILS ->
    // returns `uncertain`, AND dispatch neither switches channels nor auto-retries!
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", 1_700_602_000_000);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_h = Arc::clone(&cancel);
        let pasted = Arc::new(AtomicBool::new(false));
        let pasted_p = Arc::clone(&pasted);
        let pasted_r = Arc::clone(&pasted);
        let clear_keys = Arc::new(AtomicUsize::new(0));
        let ck = Arc::clone(&clear_keys);
        let enter_keys = Arc::new(AtomicUsize::new(0));
        let ek = Arc::clone(&enter_keys);
        let post_paste_reads = Arc::new(AtomicUsize::new(0));
        let ppr = Arc::clone(&post_paste_reads);

        let pty = Arc::new(make_pty_channel());
        let fallback = Arc::new(MockChannel::new("fallback", &[], true, "queued", ""));
        let mut registry: BTreeMap<String, RegisteredChannel> = BTreeMap::new();
        registry.insert(
            "pty".into(),
            RegisteredChannel {
                channel: pty,
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        registry.insert(
            "fallback".into(),
            RegisteredChannel {
                channel: fallback,
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let cfg = EngineMailConfig {
            channels: vec!["pty".into(), "fallback".into()],
            retry_wait_ms: 10,
            max_fail_rounds: 3,
            ..Default::default()
        };
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify text");
        ctx.project_root = Some(tmp.path().to_path_buf());
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t1".into());
        ctx.letter_id = Some(id.clone());
        ctx.mail_ids = vec![id];
        ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => HcResult {
                    status: 0,
                    out: live_claude_hc_json("t1", "idle"),
                    err: String::new(),
                    error: None,
                },
                "read" => {
                    if pasted_r.load(Ordering::SeqCst) {
                        // First post-paste read verifies paste; right after it we flip cancel!
                        if ppr.fetch_add(1, Ordering::SeqCst) == 0 {
                            cancel_h.store(true, Ordering::SeqCst);
                        }
                        // Box refuses to clear (text stays stuck) -> scrub fails with clear_failed!
                        HcResult {
                            status: 0,
                            out: render_pty_box("notify text"),
                            err: String::new(),
                            error: None,
                        }
                    } else {
                        HcResult {
                            status: 0,
                            out: render_pty_box(""),
                            err: String::new(),
                            error: None,
                        }
                    }
                }
                "paste-no-enter" => {
                    pasted_p.store(true, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                "keys" => {
                    if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                        ek.fetch_add(1, Ordering::SeqCst);
                    } else {
                        ck.fetch_add(1, Ordering::SeqCst);
                    }
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        }))));

        // Run directly via PtyChannel first to verify `uncertain` on scrub failure
        ctx.cancel = Some(cancel);
        let direct = registry["pty"].channel.deliver(&ctx);
        assert!(
            !direct.ok && direct.uncertain,
            "scrub failure after cancel before Enter MUST return uncertain: {direct:?}"
        );
        assert!(
            direct
                .reason
                .as_deref()
                .is_some_and(|r| r.starts_with("cancel_scrub_")),
            "{direct:?}"
        );
        assert!(clear_keys.load(Ordering::SeqCst) > 0, "must attempt scrub clear");
        assert_eq!(enter_keys.load(Ordering::SeqCst), 0, "must never press Enter");

        // Now verify dispatch: uncertain `cancel_scrub_*` neither switches to `fallback` nor retries rounds!
        struct CancelScrubUncertainChan;
        impl MailChannel for CancelScrubUncertainChan {
            fn meta(&self) -> ChannelMeta {
                ChannelMeta {
                    name: "pty",
                    needs: &[],
                }
            }
            fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
                ChannelProbe::available()
            }
            fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
                ChannelOutcome::uncertain("pty", "cancel_scrub_clear_failed")
            }
        }
        let mut reg2 = BTreeMap::new();
        reg2.insert(
            "pty".into(),
            RegisteredChannel {
                channel: Arc::new(CancelScrubUncertainChan),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        reg2.insert(
            "fallback".into(),
            RegisteredChannel {
                channel: Arc::new(MockChannel::new("fallback", &[], true, "queued", "")),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let mut locks = 0usize;
        let mut unlocks = 0usize;
        let mut sleeps = Vec::<u64>::new();
        let mut lock_fn = || -> Result<(), String> {
            locks += 1;
            Ok(())
        };
        let mut unlock_fn = || -> Result<(), String> {
            unlocks += 1;
            Ok(())
        };
        let mut sleep_fn = |ms: u64| sleeps.push(ms);
        let mut hooks = UnifiedLockHooks {
            lock: &mut lock_fn,
            unlock: &mut unlock_fn,
            read_screen: None,
            is_circuit_open: None,
            slash_probe: None,
            wait_receipt: None,
            sleep_fn: Some(&mut sleep_fn),
        };
        let opts = UnifiedRoundsOpts {
            root: Some(tmp.path()),
            role: "supervisor",
            raw_command_channels: &[],
            single_round: false,
            now_ms: Some(1_700_602_001_000),
        };
        let rres = run_unified_delivery_rounds(&ctx, &cfg, &reg2, &opts, &mut hooks);
        assert_eq!(rres.rounds, 1, "cancel_scrub uncertain MUST NOT auto-retry: {rres:?}");
        assert_eq!(rres.attempts.len(), 1, "cancel_scrub uncertain MUST NOT switch to fallback: {rres:?}");
        assert_eq!(rres.attempts[0].channel, "pty");
        assert!(sleeps.is_empty());
        assert_eq!(locks, 1);
        assert_eq!(unlocks, 1);
    }

    // Sub-case B: RawCommand pasted -> cancelled before Enter -> scrub ok (retryable) & scrub fail (uncertain)
    for scrub_succeeds in [true, false] {
        let tmp = setup_mail_project();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_p = Arc::clone(&cancel);
        let cleared = Arc::new(AtomicBool::new(false));
        let cleared_r = Arc::clone(&cleared);
        let cleared_k = Arc::clone(&cleared);
        let clear_keys = Arc::new(AtomicUsize::new(0));
        let ck = Arc::clone(&clear_keys);
        let enter_keys = Arc::new(AtomicUsize::new(0));
        let ek = Arc::clone(&enter_keys);

        let ch = make_pty_channel();
        let mut ctx = ChannelContext::new("claude", PayloadKind::RawCommand, "/status");
        ctx.project_root = Some(tmp.path().to_path_buf());
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t1".into());
        ctx.cancel = Some(cancel);
        ctx.extra.insert("submit".into(), json!(true));
        ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => HcResult {
                    status: 0,
                    out: live_claude_hc_json("t1", "idle"),
                    err: String::new(),
                    error: None,
                },
                "paste-no-enter" => {
                    // Cancel right after paste succeeds, before Enter!
                    cancel_p.store(true, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                "read" => {
                    let body = if scrub_succeeds && cleared_r.load(Ordering::SeqCst) {
                        ""
                    } else {
                        "/status"
                    };
                    HcResult {
                        status: 0,
                        out: render_pty_box(body),
                        err: String::new(),
                        error: None,
                    }
                }
                "keys" => {
                    if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                        ek.fetch_add(1, Ordering::SeqCst);
                    } else {
                        ck.fetch_add(1, Ordering::SeqCst);
                        if scrub_succeeds {
                            cleared_k.store(true, Ordering::SeqCst);
                        }
                    }
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        }))));

        let out = ch.deliver(&ctx);
        assert!(clear_keys.load(Ordering::SeqCst) > 0, "RawCommand must scrub on post-paste cancel");
        assert_eq!(enter_keys.load(Ordering::SeqCst), 0, "RawCommand must not send Enter after cancel");
        if scrub_succeeds {
            assert!(!out.ok && !out.uncertain, "RawCommand scrub ok must be retryable failure: {out:?}");
            assert_eq!(out.reason.as_deref(), Some("cancelled"));
        } else {
            assert!(!out.ok && out.uncertain, "RawCommand scrub fail must be uncertain: {out:?}");
            assert!(
                out.reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("cancel_scrub_")),
                "{out:?}"
            );
        }
    }
}

#[test]
fn m1e_c1492_s3_1_new_system_mail_rotating_enqueues_then_delivers_on_tick() {
    use codinghub_mail::mail::list_queue;

    const T0: i64 = 1_700_603_000_000;
    let tmp = setup_mail_project();
    reset_housekeeping_throttle(Some(tmp.path()));

    let is_rotating = Arc::new(AtomicBool::new(true));
    let rot_h = Arc::clone(&is_rotating);
    let delivered = Arc::new(AtomicUsize::new(0));
    let del_c = Arc::clone(&delivered);

    struct OkChan(Arc<AtomicUsize>);
    impl MailChannel for OkChan {
        fn meta(&self) -> ChannelMeta {
            ChannelMeta {
                name: "ok-ch",
                needs: &[],
            }
        }
        fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
            ChannelProbe::available()
        }
        fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            ChannelOutcome::delivered("ok-ch", None)
        }
        fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
            Some(true)
        }
    }
    let mut reg = BTreeMap::new();
    reg.insert(
        "ok-ch".into(),
        RegisteredChannel {
            channel: Arc::new(OkChan(del_c)),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );

    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()),
        hc: Some(Arc::new(move |_args: &[String], _ms: u64| {
            let mut labels = Map::new();
            if rot_h.load(Ordering::SeqCst) {
                labels.insert("codinghub.lifecycle".into(), json!("rotating"));
            }
            HcResult {
                status: 0,
                out: json!({
                    "name": "t1", "state": "live", "agent": "claude",
                    "status": { "state": "idle", "app": "claude" },
                    "labels": labels
                })
                .to_string(),
                err: String::new(),
                error: None,
            }
        })),
        hc_timeout_ms: Some(500),
        hc_write_timeout_ms: Some(500),
        log: None,
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        paste: None,
        now: Some(Arc::new(move || T0 + 10_000)),
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["ok-ch".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    });

    // 1. New system mail while rotating MUST enqueue first, then return hold + timeout: true
    let res = deliver_system_now(
        &ctx,
        "supervisor",
        "important system notice during rotation",
        &DeliverSystemNowOpts {
            from: "leader".into(),
            msg_type: Some("task".into()),
            await_ms: 5_000,
            ..Default::default()
        },
    );
    assert!(!res.ok, "{res:?}");
    assert_eq!(res.hold.as_deref(), Some("rotating"), "{res:?}");
    assert!(res.timeout, "rotating immediate hold must set timeout=true: {res:?}");
    let id = res.id.clone().expect("new system mail must return enqueued id");
    assert_eq!(list_queue(tmp.path(), "supervisor").len(), 1);
    let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
    assert_eq!(rec["holdReason"], "rotating");

    // 2. Once rotation finishes, a subsequent courier tick delivers the queued system letter!
    is_rotating.store(false, Ordering::SeqCst);
    let tick = run_courier_tick(&ctx);
    assert_eq!(tick.roles[0].outcome, "notified", "{tick:?}");
    assert_eq!(delivered.load(Ordering::SeqCst), 1);
}

#[test]
fn m1e_c1492_s3_2_system_mail_immediate_return_preserves_hold_reason_and_timeout() {
    const T0: i64 = 1_700_604_000_000;

    // A. `!active && !due` WITH existing `holdReason: "blocked"` -> returns "blocked" + timeout: true
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p = Map::new();
        p.insert("holdReason".into(), json!("blocked"));
        p.insert("lastNotifyAttemptAt".into(), json!(T0 + 500));
        transition_mail(tmp.path(), "supervisor", &id, p, None).unwrap();

        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "idle"),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                enqueued_id: Some(id),
                await_ms: 5_000,
                ..Default::default()
            },
        );
        assert!(!res.ok);
        assert_eq!(
            res.hold.as_deref(),
            Some("blocked"),
            "must preserve letter's existing holdReason over retry_wait: {res:?}"
        );
        assert!(res.timeout, "!active && !due must set timeout=true: {res:?}");
    }

    // B. `!active && !due` WITHOUT `holdReason` -> falls back to "retry_wait" + timeout: true
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let mut p = Map::new();
        p.insert("lastNotifyAttemptAt".into(), json!(T0 + 500));
        transition_mail(tmp.path(), "supervisor", &id, p, None).unwrap();

        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "idle"),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                enqueued_id: Some(id),
                await_ms: 5_000,
                ..Default::default()
            },
        );
        assert!(!res.ok);
        assert_eq!(res.hold.as_deref(), Some("retry_wait"), "{res:?}");
        assert!(res.timeout, "retry_wait fallback must set timeout=true: {res:?}");
    }

    // C. Gate hold (`blocked`) -> returns hold: Some("blocked") + timeout: true
    {
        let tmp = setup_mail_project();
        let id = enqueue_one(tmp.path(), "supervisor", T0);
        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
                status: 0,
                out: live_claude_hc_json("t1", "blocked"),
                err: String::new(),
                error: None,
            })),
            hc_timeout_ms: Some(500),
            hc_write_timeout_ms: Some(500),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            paste: None,
            now: Some(Arc::new(move || T0 + 1_000)),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });
        let res = deliver_system_now(
            &ctx,
            "supervisor",
            "",
            &DeliverSystemNowOpts {
                from: "leader".into(),
                enqueued_id: Some(id),
                await_ms: 5_000,
                ..Default::default()
            },
        );
        assert!(!res.ok);
        assert_eq!(res.hold.as_deref(), Some("blocked"), "{res:?}");
        assert!(res.timeout, "gate hold must set timeout=true: {res:?}");
    }
}

#[test]
fn m1e_c1492_s4_1_watch_stale_check_iso_string_and_heartbeat_key() {
    const T0: i64 = 1_700_605_000_000;
    let tmp = setup_mail_project();
    reset_housekeeping_throttle(Some(tmp.path()));

    // Pre-seed 1 notified unread letter so tick must run recipient idle probe
    let id1 = enqueue_one(tmp.path(), "supervisor", T0 - 140_000);
    let mut p1 = Map::new();
    p1.insert("notifiedAt".into(), json!(T0 - 130_000));
    transition_mail(tmp.path(), "supervisor", &id1, p1, None).unwrap();
    let _id2 = enqueue_one(tmp.path(), "supervisor", T0);

    // Watch state.json uses `heartbeat` key with an ISO-8601 string (matching `watch-once.mjs:228`)
    // that is stale relative to T0!
    let watch_dir = tmp.path().join("work/runtime/mail-watch/supervisor");
    fs::create_dir_all(&watch_dir).unwrap();
    fs::write(
        watch_dir.join("watch.state.json"),
        json!({
            "pid": std::process::id(),
            "heartbeat": "2020-01-01T00:00:00.000Z"
        })
        .to_string(),
    )
    .unwrap();

    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()),
        hc: Some(Arc::new(|_args: &[String], _ms: u64| HcResult {
            status: 0,
            out: live_claude_hc_json("t1", "idle"),
            err: String::new(),
            error: None,
        })),
        hc_timeout_ms: Some(500),
        hc_write_timeout_ms: Some(500),
        log: None,
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        paste: None,
        now: Some(Arc::new(move || T0 + 1_000)),
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: None,
        mail_spec_override: Some(Arc::new(|_| {
            Some(EngineMailConfig {
                channels: vec!["watch".into()],
                retry_wait_ms: 50,
                max_fail_rounds: 1,
                ..Default::default()
            })
        })),
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    });
    let tick = run_courier_tick(&ctx);
    assert_eq!(
        tick.roles[0].hold.as_deref(),
        Some("notified_unread"),
        "ISO `heartbeat` stale watch MUST be treated as busy, not fall back to hc_status=idle: {tick:?}"
    );
}

#[test]
fn m1e_c1492_s4_2_manual_send_manual_clear_marks_stash_state_manual_clear() {
    use codinghub_mail::steps::stash::list_stashes;

    const T0: i64 = 1_700_606_000_000;
    let tmp = setup_mail_project();
    let _id = enqueue_one(tmp.path(), "supervisor", T0);

    // Placeholder text that mutates slightly on clear (so it's NOT placeholder_dropped)
    // yet never becomes empty (`ready`) -> `clear_input` returns Err("manual_clear")!
    let key_sent = Arc::new(AtomicUsize::new(0));
    let ks_r = Arc::clone(&key_sent);
    let ks_k = Arc::clone(&key_sent);

    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            match cmd {
                "get" => HcResult {
                    status: 0,
                    out: live_claude_hc_json("t1", "idle"),
                    err: String::new(),
                    error: None,
                },
                "read" => {
                    let text = if ks_r.load(Ordering::SeqCst) == 0 {
                        "──────────────\n❯ Try \"sticky draft\"\n──────────────\n"
                    } else {
                        "──────────────\n❯ sticky draft still here\n──────────────\n"
                    };
                    HcResult {
                        status: 0,
                        out: text.into(),
                        err: String::new(),
                        error: None,
                    }
                }
                "keys" => {
                    ks_k.fetch_add(1, Ordering::SeqCst);
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
                _ => HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                },
            }
        })),
        hc_timeout_ms: Some(1_000),
        hc_write_timeout_ms: Some(1_000),
        log: None,
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        paste: None,
        now: Some(Arc::new(move || T0 + 1_000)),
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: None,
        mail_spec_override: None,
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(rotating_state_safe),
        env: Some(HashMap::new()),
    });

    let res = manual_send(&ctx, "t1", Some("supervisor"));
    assert!(!res.ok);
    assert_eq!(res.state.as_deref(), Some("manual_clear"), "{res:?}");
    let stashes = list_stashes(tmp.path(), "supervisor");
    assert_eq!(stashes.len(), 1, "stash must be preserved: {stashes:?}");
    assert_eq!(
        stashes[0].meta.state, "manual_clear",
        "stash metadata state must be marked manual_clear: {:?}",
        stashes[0].meta
    );
    assert_eq!(stashes[0].meta.confirmed_draft, Some(true));
}

#[test]
fn m1e_c1492_s4_3_editor_rejects_blocked_and_keeps_legacy_when_status_unavailable() {
    use codinghub_mail::channels::editor::{EditorChannel, EditorTerminal, EnvCheck, KeyResult};
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let wrapper = tmp.path().join("editor-wrapper.sh");
    fs::write(&wrapper, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let editor_dir = tmp.path().join("ed");
    let key_calls = Arc::new(AtomicUsize::new(0));

    struct CountingTerm(Arc<AtomicUsize>);
    impl EditorTerminal for CountingTerm {
        fn send_keys(&self, _ctx: &ChannelContext, _key: &str) -> KeyResult {
            self.0.fetch_add(1, Ordering::SeqCst);
            KeyResult {
                ok: true,
                reason: None,
            }
        }
        fn read_screen_text(&self, _ctx: &ChannelContext) -> Option<String> {
            None
        }
        fn locate(
            &self,
            _ctx: &ChannelContext,
            _screen: &str,
        ) -> Option<codinghub_mail::input::lib::LocateResult> {
            None
        }
        fn can_verify(&self, _ctx: &ChannelContext) -> bool {
            false
        }
        fn check_editor_env(&self, _ctx: &ChannelContext, _wrapper: &Path) -> EnvCheck {
            EnvCheck::Ok { checked: true }
        }
    }

    let ch = EditorChannel::with_terminal(Arc::new(CountingTerm(Arc::clone(&key_calls))));
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello");
    ctx.seat = Some("supervisor".into());
    ctx.params.insert("enabled".into(), json!(true));
    ctx.params
        .insert("assetPath".into(), json!(wrapper.display().to_string()));
    ctx.params
        .insert("editorDir".into(), json!(editor_dir.display().to_string()));

    // 1. `status_hint == "blocked"` -> probe unavailable & deliver rejected with 0 keys sent!
    ctx.status_hint = Some("blocked".into());
    let p_blocked = ch.probe(&ctx);
    assert!(!p_blocked.available, "blocked must reject probe: {p_blocked:?}");
    assert_eq!(p_blocked.reason.as_deref(), Some("editor_requires_idle"));
    let d_blocked = ch.deliver(&ctx);
    assert!(!d_blocked.ok && !d_blocked.delivered, "blocked must reject deliver: {d_blocked:?}");
    assert_eq!(d_blocked.reason.as_deref(), Some("editor_busy_unsupported"));
    assert_eq!(key_calls.load(Ordering::SeqCst), 0);

    // 2. Status unavailable (`None`) -> legacy behavior preserved (probe available)!
    ctx.status_hint = None;
    let p_none = ch.probe(&ctx);
    assert!(p_none.available, "unavailable status must preserve legacy behavior: {p_none:?}");
}

// ===========================================================================
// C1498 (#1, #2, #3) & C1502 (#1-#4) regression tests
// ===========================================================================

#[test]
fn m1e_c1498_1_cancel_after_paste_with_draft_restores_draft_exactly_once() {
    use codinghub_mail::channels::pty::{MailRuntimeHooks, PtyChannel};
    use codinghub_mail::steps::stash::list_stashes;

    let tmp = setup_mail_project();
    let id = enqueue_one(tmp.path(), "supervisor", 1_700_701_000_000);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_h = Arc::clone(&cancel);

    let box_text = Arc::new(Mutex::new("keep-this-user-draft".to_string()));
    let box_read = Arc::clone(&box_text);
    let box_paste = Arc::clone(&box_text);
    let box_keys = Arc::clone(&box_text);

    let pasted_payloads = Arc::new(Mutex::new(Vec::<String>::new()));
    let pp = Arc::clone(&pasted_payloads);
    let enter_keys = Arc::new(AtomicUsize::new(0));
    let ek = Arc::clone(&enter_keys);
    let mail_pasted = Arc::new(AtomicBool::new(false));
    let mp_p = Arc::clone(&mail_pasted);
    let mp_r = Arc::clone(&mail_pasted);
    let post_paste_reads = Arc::new(AtomicUsize::new(0));
    let ppr = Arc::clone(&post_paste_reads);

    let hooks = MailRuntimeHooks::new(
        Arc::new(|_| false),
        Arc::new(|_, _, _| None),
        Arc::new(|_, _| false),
        Arc::new(|_, _| None),
        Arc::new(|_, _, _, _| {}),
        Arc::new(|_, _, _| {}),
    );
    let pty = PtyChannel::new(hooks);

    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify-body-c1498");
    ctx.project_root = Some(tmp.path().to_path_buf());
    ctx.seat = Some("supervisor".into());
    ctx.terminal = Some("t2sp".into());
    ctx.letter_id = Some(id.clone());
    ctx.mail_ids = vec![id];
    ctx.cancel = Some(Arc::clone(&cancel));
    ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
        let cmd = args.first().map(String::as_str).unwrap_or("");
        match cmd {
            "get" => HcResult {
                status: 0,
                out: live_claude_hc_json("t2sp", "idle"),
                err: String::new(),
                error: None,
            },
            "read" => {
                if mp_r.load(Ordering::SeqCst) && ppr.fetch_add(1, Ordering::SeqCst) == 0 {
                    // First read after mail paste verifies the paste, then flips cancel!
                    cancel_h.store(true, Ordering::SeqCst);
                }
                let cur = box_read.lock().unwrap().clone();
                HcResult {
                    status: 0,
                    out: render_pty_box(&cur),
                    err: String::new(),
                    error: None,
                }
            }
            "paste-no-enter" => {
                let text = args.get(2).cloned().unwrap_or_default();
                pp.lock().unwrap().push(text.clone());
                if text.contains("notify-body-c1498") {
                    mp_p.store(true, Ordering::SeqCst);
                }
                *box_paste.lock().unwrap() = text;
                HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                }
            }
            "keys" => {
                if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                    ek.fetch_add(1, Ordering::SeqCst);
                } else {
                    box_keys.lock().unwrap().clear();
                }
                HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                }
            }
            _ => HcResult {
                status: 0,
                out: "ok".into(),
                err: String::new(),
                error: None,
            },
        }
    }))));

    let out = pty.deliver(&ctx);
    assert!(!out.ok && !out.delivered, "cancelled delivery must not succeed: {out:?}");
    assert!(!out.uncertain, "successful scrub+restore must not be uncertain: {out:?}");
    assert_eq!(out.reason.as_deref(), Some("cancelled"));
    assert_eq!(enter_keys.load(Ordering::SeqCst), 0, "must never press Enter after cancel");
    assert_eq!(
        box_text.lock().unwrap().as_str(),
        "keep-this-user-draft",
        "draft must be restored into the input box"
    );
    let draft_pastes = pasted_payloads
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.as_str() == "keep-this-user-draft")
        .count();
    assert_eq!(draft_pastes, 1, "draft must be pasted back exactly once");
    let remaining_stashes = list_stashes(tmp.path(), "supervisor");
    assert!(
        remaining_stashes.is_empty(),
        "restored draft must not remain pending_restore: {remaining_stashes:?}"
    );
}

#[test]
fn m1e_c1498_2_lock_busy_no_attempt_escalation_and_dead_pid_immediate_steal() {
    use codinghub_mail::constants::transition_queued;
    use codinghub_mail::steps::lock::{
        AcquireDeliverOpts, acquire_deliver_lock, deliver_lock_path, proc_start_ticks,
        read_deliver_lock,
    };

    // Part A: `lock_busy` must record holdReason="lock_busy" without incrementing attempts or escalating.
    let tmp = setup_mail_project();
    let t0 = 1_700_702_000_000i64;
    let id = enqueue_one(tmp.path(), "supervisor", t0);
    // Prime attempts = 2 (max_fail_rounds = 3): one real failure would escalate,
    // but lock_busy must NOT increment attempts or escalate!
    let mut pre = Map::new();
    pre.insert("attempts".into(), json!(2));
    let _ = transition_queued(tmp.path(), "supervisor", &id, pre, None);

    let cfg = EngineMailConfig {
        channels: vec!["pty".into()],
        retry_wait_ms: 10,
        max_fail_rounds: 3,
        ..Default::default()
    };
    let mut registry: BTreeMap<String, RegisteredChannel> = BTreeMap::new();
    registry.insert(
        "pty".into(),
        RegisteredChannel {
            channel: Arc::new(MockChannel::new("pty", &[], true, "queued", "")),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "msg");
    ctx.project_root = Some(tmp.path().to_path_buf());
    ctx.seat = Some("supervisor".into());
    ctx.terminal = Some("t2sp".into());
    ctx.mail_ids = vec![id.clone()];

    let mut lock_fn = || -> Result<(), String> { Err("lock_busy".into()) };
    let mut unlock_fn = || -> Result<(), String> { Ok(()) };
    let mut hooks = UnifiedLockHooks {
        lock: &mut lock_fn,
        unlock: &mut unlock_fn,
        read_screen: None,
        is_circuit_open: None,
        slash_probe: None,
        wait_receipt: None,
        sleep_fn: None,
    };
    let res = run_unified_delivery_rounds(
        &ctx,
        &cfg,
        &registry,
        &UnifiedRoundsOpts {
            root: Some(tmp.path()),
            role: "supervisor",
            raw_command_channels: &[],
            single_round: true,
            now_ms: Some(t0 + 100),
        },
        &mut hooks,
    );
    assert!(!res.escalated, "lock_busy must never escalate: {res:?}");
    assert_eq!(res.reason.as_deref(), Some("lock_busy"));
    let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
    assert_eq!(rec.get("state").and_then(Value::as_str), Some("queued"));
    assert_eq!(rec.get("holdReason").and_then(Value::as_str), Some("lock_busy"));
    assert_eq!(
        rec.get("attempts").and_then(Value::as_u64),
        Some(2),
        "lock_busy must not increment attempts"
    );

    // Part B: Dead owner PID (process exited) and PID reuse (wrong procStart) are stolen immediately.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let dead_pid = child.id();
    let _ = child.wait();
    let lock_file = deliver_lock_path(tmp.path(), "supervisor");
    std::fs::create_dir_all(lock_file.parent().unwrap()).unwrap();
    std::fs::write(
        &lock_file,
        format!(
            "{}\n",
            json!({
                "pid": dead_pid,
                "owner": "courier",
                "token": "dead-owner-tok",
                "at": t0,
                "procStart": 12345u64
            })
        ),
    )
    .unwrap();
    let stolen_dead = acquire_deliver_lock(
        tmp.path(),
        "supervisor",
        t0 + 500, // well within 120s TTL!
        std::process::id(),
        &AcquireDeliverOpts::default(),
    );
    assert!(stolen_dead.ok && stolen_dead.stole, "dead owner lock must be stolen immediately: {stolen_dead:?}");
    let cur_lock = read_deliver_lock(tmp.path(), "supervisor").unwrap();
    assert_eq!(cur_lock.pid, std::process::id());
    if let Some(real_start) = proc_start_ticks(std::process::id()) {
        assert_eq!(cur_lock.proc_start, Some(real_start));
        // Overwrite with same live PID but mismatched procStart (simulating PID reuse).
        std::fs::write(
            &lock_file,
            format!(
                "{}\n",
                json!({
                    "pid": std::process::id(),
                    "owner": "courier",
                    "token": "reused-pid-tok",
                    "at": t0 + 500,
                    "procStart": real_start.wrapping_add(999)
                })
            ),
        )
        .unwrap();
        let stolen_reused = acquire_deliver_lock(
            tmp.path(),
            "supervisor",
            t0 + 600,
            std::process::id(),
            &AcquireDeliverOpts::default(),
        );
        assert!(
            stolen_reused.ok && stolen_reused.stole,
            "PID-reused lock (procStart mismatch) must be stolen immediately: {stolen_reused:?}"
        );
    }
}

#[test]
fn m1e_c1498_3_cancel_scrub_enforces_1s_deadline_and_fails_as_uncertain() {
    use codinghub_mail::channels::pty::{MailRuntimeHooks, PtyChannel};
    use std::time::Duration;

    let tmp = setup_mail_project();
    let id = enqueue_one(tmp.path(), "supervisor", 1_700_703_000_000);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_h = Arc::clone(&cancel);
    let pasted = Arc::new(AtomicBool::new(false));
    let pasted_p = Arc::clone(&pasted);
    let pasted_r = Arc::clone(&pasted);
    let post_paste_reads = Arc::new(AtomicUsize::new(0));
    let ppr = Arc::clone(&post_paste_reads);

    let hooks = MailRuntimeHooks::new(
        Arc::new(|_| false),
        Arc::new(|_, _, _| None),
        Arc::new(|_, _| false),
        Arc::new(|_, _| None),
        Arc::new(|_, _, _, _| {}),
        Arc::new(|_, _, _| {}),
    );
    let pty = PtyChannel::new(hooks);

    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "notify-slow-scrub");
    ctx.project_root = Some(tmp.path().to_path_buf());
    ctx.seat = Some("supervisor".into());
    ctx.terminal = Some("t2sp".into());
    ctx.letter_id = Some(id.clone());
    ctx.mail_ids = vec![id];
    ctx.cancel = Some(Arc::clone(&cancel));
    ctx.hc_runner = Some(HcHook(Arc::new(FnHcRunner(move |args: &[String], _ms: u64| {
        let cmd = args.first().map(String::as_str).unwrap_or("");
        match cmd {
            "get" => HcResult {
                status: 0,
                out: live_claude_hc_json("t2sp", "idle"),
                err: String::new(),
                error: None,
            },
            "read" => {
                if pasted_r.load(Ordering::SeqCst) {
                    if ppr.fetch_add(1, Ordering::SeqCst) == 0 {
                        cancel_h.store(true, Ordering::SeqCst);
                    } else {
                        // Simulate slow hc during scrub (>1.5s total if uncapped).
                        std::thread::sleep(Duration::from_millis(260));
                    }
                    HcResult {
                        status: 0,
                        out: render_pty_box("notify-slow-scrub"),
                        err: String::new(),
                        error: None,
                    }
                } else {
                    HcResult {
                        status: 0,
                        out: render_pty_box(""),
                        err: String::new(),
                        error: None,
                    }
                }
            }
            "paste-no-enter" => {
                pasted_p.store(true, Ordering::SeqCst);
                HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                }
            }
            "keys" => {
                std::thread::sleep(Duration::from_millis(260));
                HcResult {
                    status: 0,
                    out: "ok".into(),
                    err: String::new(),
                    error: None,
                }
            }
            _ => HcResult {
                status: 0,
                out: "ok".into(),
                err: String::new(),
                error: None,
            },
        }
    }))));

    let started = std::time::Instant::now();
    let out = pty.deliver(&ctx);
    let elapsed = started.elapsed();
    assert!(out.uncertain, "scrub hitting 1s deadline must return uncertain: {out:?}");
    assert!(
        out.reason
            .as_deref()
            .is_some_and(|r| r.starts_with("cancel_scrub_")),
        "expected cancel_scrub_* reason: {out:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1_600),
        "scrub must stop around 1s deadline (not outlive 1.5s grace), elapsed={elapsed:?}"
    );
}

#[test]
fn m1e_c1502_submit_uncertain_receipt_wait_no_channel_switch_and_three_way_single_enter() {
    use codinghub_mail::flow::CourierCtx;
    use std::time::Duration;
    // Part A: `submit_uncertain` waits for receipt; if receipt arrives -> queued;
    // if no receipt arrives -> does NOT switch to fallback channel, records holdReason="submit_uncertain".
    {
        let tmp = setup_mail_project();
        let t0 = 1_700_704_000_000i64;
        let id = enqueue_one(tmp.path(), "supervisor", t0);

        let ch_pty = Arc::new(MockChannel::new("pty", &[], true, "unknown", "submit_uncertain"));
        let ch_fb = Arc::new(MockChannel::new("fallback", &[], true, "queued", ""));
        let mut registry: BTreeMap<String, RegisteredChannel> = BTreeMap::new();
        registry.insert(
            "pty".into(),
            RegisteredChannel {
                channel: ch_pty.clone(),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        registry.insert(
            "fallback".into(),
            RegisteredChannel {
                channel: ch_fb.clone(),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );
        let cfg = EngineMailConfig {
            channels: vec!["pty".into(), "fallback".into()],
            retry_wait_ms: 30_000,
            max_fail_rounds: 3,
            ..Default::default()
        };
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "msg");
        ctx.project_root = Some(tmp.path().to_path_buf());
        ctx.seat = Some("supervisor".into());
        ctx.terminal = Some("t2sp".into());
        ctx.mail_ids = vec![id.clone()];

        // A1: receipt arrives during wait -> succeeds!
        let waited = Arc::new(AtomicBool::new(false));
        let waited_c = Arc::clone(&waited);
        let mut lock_fn = || -> Result<(), String> { Ok(()) };
        let mut unlock_fn = || -> Result<(), String> { Ok(()) };
        let mut wait_ok = move |_ch: &str, _rem: u64| -> Option<Value> {
            waited_c.store(true, Ordering::SeqCst);
            Some(json!({"ack": "late_receipt"}))
        };
        let mut hooks_ok = UnifiedLockHooks {
            lock: &mut lock_fn,
            unlock: &mut unlock_fn,
            read_screen: None,
            is_circuit_open: None,
            slash_probe: None,
            wait_receipt: Some(&mut wait_ok),
            sleep_fn: None,
        };
        let r_ok = deliver_with_unified_lock(&ctx, &cfg, &registry, &[], &mut hooks_ok);
        assert!(waited.load(Ordering::SeqCst), "submit_uncertain must wait for receipt");
        assert_eq!(r_ok.outcome, "queued", "late receipt must settle submit_uncertain: {r_ok:?}");
        assert_eq!(ch_fb.calls.load(Ordering::SeqCst), 0, "must not switch to fallback");

        // A2: no receipt -> does NOT switch to fallback, records submit_uncertain + lastNotifyAttemptAt
        let mut wait_none = |_ch: &str, _rem: u64| -> Option<Value> { None };
        let mut hooks_none = UnifiedLockHooks {
            lock: &mut lock_fn,
            unlock: &mut unlock_fn,
            read_screen: None,
            is_circuit_open: None,
            slash_probe: None,
            wait_receipt: Some(&mut wait_none),
            sleep_fn: None,
        };
        let r_none = run_unified_delivery_rounds(
            &ctx,
            &cfg,
            &registry,
            &UnifiedRoundsOpts {
                root: Some(tmp.path()),
                role: "supervisor",
                raw_command_channels: &[],
                single_round: true,
                now_ms: Some(t0 + 100),
            },
            &mut hooks_none,
        );
        assert_eq!(r_none.outcome, "failed");
        assert_eq!(r_none.reason.as_deref(), Some("submit_uncertain"));
        assert_eq!(
            ch_fb.calls.load(Ordering::SeqCst),
            0,
            "submit_uncertain without receipt must NOT switch channels"
        );
        let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
        assert_eq!(rec.get("holdReason").and_then(Value::as_str), Some("submit_uncertain"));
        assert_eq!(rec.get("lastNotifyAttemptAt").and_then(Value::as_i64), Some(t0 + 100));
    }

    // Part B (C1502 #4): Real PtyChannel, draft in box, screen updates 1s after Enter;
    // run_courier_tick + deliver_system_now + manual_send hit the seat concurrently ->
    // EXACTLY ONE Enter!
    {
        let tmp = setup_mail_project();
        let t0 = 1_700_705_000_000i64;
        let eq = enqueue_mail(
            tmp.path(),
            &EnqueueMailRequest {
                from: "system".into(),
                to: "supervisor".into(),
                msg_type: Some("system".into()),
                system: true,
                signed: "[from: system] c1502-three-way".into(),
                now: Some(t0),
                ..Default::default()
            },
        )
        .unwrap();
        let letter_id = eq.id;

        #[derive(Default)]
        struct SharedTerm {
            box_text: String,
            enter_at: Option<std::time::Instant>,
            enter_count: usize,
            labels: Map<String, Value>,
        }
        let term_state = Arc::new(Mutex::new(SharedTerm {
            box_text: "user-draft-c1502".to_string(),
            enter_at: None,
            enter_count: 0,
            labels: Map::new(),
        }));

        let make_ctx = move |root: PathBuf, st: Arc<Mutex<SharedTerm>>| -> CourierCtx {
            let st_hc = Arc::clone(&st);
            let st_paste = Arc::clone(&st);
            let clock_start = std::time::Instant::now();
            build_courier_ctx(CourierCtxOpts {
                root: Some(root),
                hc: Some(Arc::new(move |args: &[String], _ms: u64| {
                    let cmd = args.first().map(String::as_str).unwrap_or("");
                    match cmd {
                        "get" => {
                            let mut g = st_hc.lock().unwrap();
                            let settled = g
                                .enter_at
                                .is_some_and(|at| at.elapsed() >= Duration::from_millis(1_000));
                            let status_word = if settled {
                                if g.box_text.contains("[通知]") || g.box_text.contains("封新信") {
                                    g.box_text.clear();
                                }
                                "working"
                            } else {
                                "idle"
                            };
                            let mut j: Value =
                                serde_json::from_str(&live_claude_hc_json("t1", status_word))
                                    .unwrap();
                            j["terminal"]["labels"] = Value::Object(g.labels.clone());
                            HcResult {
                                status: 0,
                                out: j.to_string(),
                                err: String::new(),
                                error: None,
                            }
                        }
                        "read" => {
                            let mut g = st_hc.lock().unwrap();
                            if g.enter_at
                                .is_some_and(|at| at.elapsed() >= Duration::from_millis(1_000))
                                && (g.box_text.contains("[通知]") || g.box_text.contains("封新信"))
                            {
                                g.box_text.clear();
                            }
                            HcResult {
                                status: 0,
                                out: render_pty_box(&g.box_text),
                                err: String::new(),
                                error: None,
                            }
                        }
                        "paste-no-enter" => {
                            let text = args.get(2).cloned().unwrap_or_default();
                            st_hc.lock().unwrap().box_text = text;
                            HcResult {
                                status: 0,
                                out: "ok".into(),
                                err: String::new(),
                                error: None,
                            }
                        }
                        "keys" => {
                            let mut g = st_hc.lock().unwrap();
                            if args.iter().any(|a| a.eq_ignore_ascii_case("enter")) {
                                g.enter_count += 1;
                                if g.enter_at.is_none() {
                                    g.enter_at = Some(std::time::Instant::now());
                                }
                            } else {
                                g.box_text.clear();
                            }
                            HcResult {
                                status: 0,
                                out: "ok".into(),
                                err: String::new(),
                                error: None,
                            }
                        }
                        "label" => {
                            let mut g = st_hc.lock().unwrap();
                            for kv in args.iter().skip(2) {
                                if let Some((k, v)) = kv.split_once('=') {
                                    if v.is_empty() {
                                        g.labels.remove(k);
                                    } else {
                                        g.labels.insert(k.to_string(), Value::String(v.to_string()));
                                    }
                                }
                            }
                            HcResult {
                                status: 0,
                                out: "ok".into(),
                                err: String::new(),
                                error: None,
                            }
                        }
                        _ => HcResult {
                            status: 0,
                            out: "ok".into(),
                            err: String::new(),
                            error: None,
                        },
                    }
                })),
                paste: Some(Arc::new(move |_term: &str, text: &str| {
                    st_paste.lock().unwrap().box_text = text.to_string();
                    codinghub_mail::pty_lock::PasteOutcome {
                        ok: true,
                        skipped: false,
                        reason: None,
                        error: None,
                        bytes: text.len(),
                        cols: 80,
                        rows: 24,
                    }
                })),
                now: Some(Arc::new(move || {
                    t0 + 1_000 + clock_start.elapsed().as_millis() as i64
                })),
                mail_spec_override: Some(Arc::new(|_| {
                    Some(EngineMailConfig {
                        channels: vec!["pty".into()],
                        retry_wait_ms: 30_000,
                        max_fail_rounds: 3,
                        ..Default::default()
                    })
                })),
                hc_timeout_ms: Some(1_000),
                hc_write_timeout_ms: Some(1_000),
                log: None,
                breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
                sleep: None,
                mail_stuck_remind: None,
                channel_registry: None,
                get_seat_state: Arc::new(|_| None),
                saw_typed_input: Arc::new(|_, _| false),
                gate_set_phase: Arc::new(|_, _, _| {}),
                rotating_state_safe: Arc::new(rotating_state_safe),
                env: Some(HashMap::new()),
            })
        };

        let barrier = Arc::new(std::sync::Barrier::new(3));

        let root1 = tmp.path().to_path_buf();
        let st1 = Arc::clone(&term_state);
        let b1 = Arc::clone(&barrier);
        let h_tick = std::thread::spawn(move || {
            let ctx = make_ctx(root1, st1);
            b1.wait();
            run_courier_tick(&ctx)
        });

        let root2 = tmp.path().to_path_buf();
        let st2 = Arc::clone(&term_state);
        let b2 = Arc::clone(&barrier);
        let lid2 = letter_id.clone();
        let h_sys = std::thread::spawn(move || {
            let ctx = make_ctx(root2, st2);
            b2.wait();
            deliver_system_now(
                &ctx,
                "supervisor",
                "[from: system] c1502-three-way",
                &DeliverSystemNowOpts {
                    enqueued_id: Some(lid2),
                    await_ms: 4_000,
                    ..Default::default()
                },
            )
        });

        let root3 = tmp.path().to_path_buf();
        let st3 = Arc::clone(&term_state);
        let b3 = Arc::clone(&barrier);
        let h_man = std::thread::spawn(move || {
            let ctx = make_ctx(root3, st3);
            b3.wait();
            // Stagger slightly so manual_send also hits right during/after the 1s submit window.
            std::thread::sleep(Duration::from_millis(200));
            let r1 = manual_send(&ctx, "t1", Some("supervisor"));
            std::thread::sleep(Duration::from_millis(1_100));
            let r2 = manual_send(&ctx, "t1", Some("supervisor"));
            (r1, r2)
        });

        let tick_res = h_tick.join().unwrap();
        let sys_res = h_sys.join().unwrap();
        let (_man1, _man2) = h_man.join().unwrap();

        let final_state = term_state.lock().unwrap();
        assert_eq!(
            final_state.enter_count, 1,
            "3-way concurrent delivery (tick + deliver_system_now + manual_send) must press Enter EXACTLY ONCE"
        );
        let tick_notified = tick_res.roles.iter().any(|r| r.outcome == "notified");
        assert!(
            (sys_res.ok && sys_res.notified)
                || (tick_notified && sys_res.hold.as_deref() == Some("lock_busy")),
            "winner must notify and loser may only observe notified or lock_busy: tick={tick_res:?}, sys={sys_res:?}"
        );
        let rec = read_mail(tmp.path(), "supervisor", &letter_id).unwrap();
        assert!(
            rec.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) > 0,
            "letter must be marked notified: {rec:?}"
        );
    }
}

#[test]
fn m1e_c1509_quiet_period_renotify_idempotency_key_and_cli_copy() {
    use codinghub_mail::steps::confirm::{advance_stuck_letters_with_osc, OscWriteResult};

    // Part 1 (C1509 #1): Notified-but-unread letter MUST be re-notified exactly
    // once after the quiet period elapses, incrementing `notificationCount` from 1 -> 2,
    // and then held again within the next quiet window.
    {
        let tmp = setup_mail_project();
        let t0 = 1_700_800_000_000i64;
        let eq = enqueue_mail(
            tmp.path(),
            &EnqueueMailRequest {
                from: "leader".into(),
                to: "supervisor".into(),
                msg_type: Some("query".into()),
                signed: "[from: leader] c1509-renotify".into(),
                now: Some(t0),
                ..Default::default()
            },
        )
        .unwrap();
        let lid = eq.id;

        let ch_pty = Arc::new(MockChannel::new("pty", &[], true, "queued", ""));
        let mut reg = BTreeMap::new();
        reg.insert(
            "pty".to_string(),
            RegisteredChannel {
                channel: ch_pty.clone(),
                default_params: Map::new(),
                spool_cleaner: None,
            },
        );

        let now_cell = Arc::new(std::sync::atomic::AtomicI64::new(t0 + 1_000));
        let now_for_ctx = Arc::clone(&now_cell);

        let ctx = build_courier_ctx(CourierCtxOpts {
            root: Some(tmp.path().to_path_buf()),
            hc: Some(Arc::new(|args: &[String], _ms: u64| {
                let cmd = args.first().map(String::as_str).unwrap_or("");
                if cmd == "get" {
                    HcResult {
                        status: 0,
                        out: live_claude_hc_json("t1", "idle"),
                        err: String::new(),
                        error: None,
                    }
                } else if cmd == "read" {
                    HcResult { status: 0, out: json!({"text": "──────────────\n❯ \n──────────────\n", "complete": true}).to_string(), err: String::new(), error: None }
                } else {
                    HcResult {
                        status: 0,
                        out: "ok".into(),
                        err: String::new(),
                        error: None,
                    }
                }
            })),
            paste: None,
            now: Some(Arc::new(move || now_for_ctx.load(Ordering::SeqCst))),
            mail_spec_override: Some(Arc::new(|_| {
                Some(EngineMailConfig {
                    channels: vec!["pty".into()],
                    retry_wait_ms: 30_000,
                    max_fail_rounds: 3,
                    ..Default::default()
                })
            })),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
            sleep: None,
            mail_stuck_remind: None,
            channel_registry: Some(Arc::new(reg)),
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(rotating_state_safe),
            env: Some(HashMap::new()),
        });

        // Tick 1: initial notification.
        let r1 = run_courier_tick(&ctx);
        assert_eq!(r1.roles.len(), 1);
        assert_eq!(r1.roles[0].outcome, "notified");
        assert_eq!(ch_pty.calls.load(Ordering::SeqCst), 1);
        let rec1 = read_mail(tmp.path(), "supervisor", &lid).unwrap();
        assert_eq!(rec1.get("notificationCount").and_then(Value::as_u64), Some(1));

        // Tick 2: still inside quiet period (t0 + 20s) -> held, no delivery.
        now_cell.store(t0 + 20_000, Ordering::SeqCst);
        let r2 = run_courier_tick(&ctx);
        assert_eq!(r2.roles[0].outcome, "held");
        assert_eq!(ch_pty.calls.load(Ordering::SeqCst), 1);

        // Tick 3: 10m ladder elapsed (t0 + 10 min + 10s) -> re-notified ONCE, notificationCount == 2.
        now_cell.store(t0 + 10 * 60_000 + 10_000, Ordering::SeqCst);
        let r3 = run_courier_tick(&ctx);
        assert_eq!(
            r3.roles[0].outcome, "notified",
            "notified-but-unread letter must be re-notified after quiet period: {:?}",
            r3.roles
        );
        assert_eq!(ch_pty.calls.load(Ordering::SeqCst), 2);
        let rec3 = read_mail(tmp.path(), "supervisor", &lid).unwrap();
        assert_eq!(rec3.get("notificationCount").and_then(Value::as_u64), Some(2));
        assert!(
            rec3.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0)
                > rec1.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0)
        );

        // Tick 4: right after re-notify (t0 + 10 min + 20s) -> held, no 3rd delivery.
        now_cell.store(t0 + 10 * 60_000 + 20_000, Ordering::SeqCst);
        let r4 = run_courier_tick(&ctx);
        assert_eq!(r4.roles[0].outcome, "held");
        assert_eq!(ch_pty.calls.load(Ordering::SeqCst), 2);
    }

    // Part 2 (C1509 #3): Internal letters enqueued with `idempotency_key` persist
    // it on disk; legacy letters without `idempotency_key` continue to read cleanly.
    {
        let tmp = setup_mail_project();
        let eq_with_key = enqueue_mail(
            tmp.path(),
            &EnqueueMailRequest {
                from: "leader".into(),
                to: "supervisor".into(),
                msg_type: Some("query".into()),
                signed: "[from: leader] c1509-idem-internal".into(),
                idempotency_key: Some("sched-job-c1509-01".into()),
                now: Some(1_700_801_000_000),
                ..Default::default()
            },
        )
        .unwrap();
        let rec = read_mail(tmp.path(), "supervisor", &eq_with_key.id).unwrap();
        assert_eq!(
            rec.get("idempotency_key").and_then(Value::as_str),
            Some("sched-job-c1509-01")
        );

        let eq_legacy = enqueue_mail(
            tmp.path(),
            &EnqueueMailRequest {
                from: "leader".into(),
                to: "supervisor".into(),
                msg_type: Some("query".into()),
                signed: "[from: leader] c1509-legacy-no-idem".into(),
                now: Some(1_700_801_000_001),
                ..Default::default()
            },
        )
        .unwrap();
        let rec_legacy = read_mail(tmp.path(), "supervisor", &eq_legacy.id).unwrap();
        assert!(rec_legacy.get("idempotency_key").is_none());
    }

    // Part 3 (C1509 #4): Legacy CLI command strings in `steps/confirm.rs` (OSC
    // retry L985) and `send.rs` (`--help` L124) replaced with `codinghub ...`
    // (without touching `codinghub-project` default prompts owned by supervisor2).
    {
        use codinghub_mail::steps::confirm::{
            save_mail_stuck_ledger, StuckLedger, StuckReminderEntry,
        };
        let tmp = setup_mail_project();
        let t_now = 1_700_802_000_000i64;
        assert!(save_mail_stuck_ledger(
            tmp.path(),
            &StuckLedger {
                v: 1,
                reminders: vec![StuckReminderEntry {
                    key: "leader|escalated|m-stuck-1".into(),
                    event: "escalated".into(),
                    role: "leader".into(),
                    reason: "pty_busy".into(),
                    ids: vec!["m-stuck-1".into()],
                    at: t_now - 60_000,
                    via: "human".into(),
                    term: Some("t0".into()),
                    osc: Some(false),
                    last_osc_at: Some(t_now - 60_000),
                    osc_reason: Some("prev_err".into()),
                }],
            },
        ));
        let osc_msgs = Arc::new(Mutex::new(Vec::<String>::new()));
        let osc_msgs_c = Arc::clone(&osc_msgs);
        let mut osc_fn = move |_term: &str, msg: &str| {
            osc_msgs_c.lock().unwrap().push(msg.to_string());
            OscWriteResult {
                ok: true,
                reason: None,
                pid: None,
                via: None,
            }
        };
        let empty_env = BTreeMap::new();
        let out = advance_stuck_letters_with_osc(
            tmp.path(),
            t_now,
            stuck_timings(&empty_env),
            &empty_env,
            |_req| codinghub_mail::steps::confirm::ReminderOutcome {
                ok: true,
                via: "human".into(),
                term: None,
                osc: None,
                osc_reason: None,
            },
            Some(&mut osc_fn),
        );
        assert_eq!(out.osc_retried.len(), 1);
        let captured = osc_msgs.lock().unwrap();
        assert!(
            captured[0].contains("codinghub mail retry|recall <ID>"),
            "expected new CLI copy, got: {}",
            captured[0]
        );
        assert!(
            !captured[0].contains("scripts/mail-admin.mjs"),
            "legacy script path must be removed: {}",
            captured[0]
        );
    }
}

#[test]
fn i546_agent_absent_notify_leader_once_after_5m() {
    const T0: i64 = 1_700_900_000_000;
    let tmp = setup_mail_project(); reset_housekeeping_throttle(Some(tmp.path()));
    let id = enqueue_one(tmp.path(), "supervisor", T0);
    transition_mail(tmp.path(), "supervisor", &id, map_from(json!({"holdReason":"agent_absent","holdSince":T0})), None).unwrap();
    let (now_cell, now_c) = { let a = Arc::new(AtomicI64::new(T0 + 299_000)); (Arc::clone(&a), a) };
    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()), hc: Some(Arc::new(|_, _| HcResult { status: 0, out: json!({"name":"t1","state":"live","agent":"bash","foreground":{"name":"bash","argv":["bash"]},"labels":{}}).to_string(), err: String::new(), error: None })),
        hc_timeout_ms: Some(500), hc_write_timeout_ms: Some(500), log: None, breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))), paste: None, now: Some(Arc::new(move || now_c.load(Ordering::SeqCst))), sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None, channel_registry: None, mail_spec_override: None, get_seat_state: Arc::new(|_| None), saw_typed_input: Arc::new(|_, _| false), gate_set_phase: Arc::new(|_, _, _| {}), rotating_state_safe: Arc::new(rotating_state_safe), env: Some(HashMap::new()),
    });
    run_courier_tick(&ctx); assert!(codinghub_mail::mail::list_queue(tmp.path(), "leader").is_empty());
    now_cell.store(T0 + 300_000, Ordering::SeqCst); run_courier_tick(&ctx);
    let lq = codinghub_mail::mail::list_queue(tmp.path(), "leader");
    assert_eq!((lq.len(), lq.first().and_then(|v| v["from"].as_str()), lq.first().and_then(|v| v["type"].as_str()), read_mail(tmp.path(), "supervisor", &id).unwrap()["agentAbsentNotifiedAt"].as_i64()), (1, Some("courier"), Some("agent_absent_alert"), Some(T0 + 300_000)));
    now_cell.store(T0 + 360_000, Ordering::SeqCst); run_courier_tick(&ctx);
    assert_eq!(codinghub_mail::mail::list_queue(tmp.path(), "leader").len(), 1);
}

#[test]
fn i522_temporarily_busy_gate_rounds_and_stuck_skip() {
    use codinghub_mail::steps::screen::{ScreenPair, ScreenRec};
    const T0: i64 = 1_700_950_000_000;
    let tmp = setup_roster_with_member("supervisor", "agy", "t1", "");
    let busy_pair = || ScreenPair { error: None, plain: String::new(), ansi: None, rec: ScreenRec { state: "busy".into(), draft_text: String::new(), typed: false, mode: "plain".into() }, why: Some("temporarily_busy".into()) };
    let id_ctx = IdentityCtx {
        root: Some(tmp.path().to_path_buf()), hc: Some(Arc::new(|_, _| HcResult { status: 0, out: json!({"name":"t1","address":"t1","state":"live","agent":"agy","status":{"state":"idle","app":"agy"},"labels":{}}).to_string(), err: String::new(), error: None })),
        hc_timeout_ms: None, hc_write_timeout_ms: None, breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))), now: Some(Arc::new(|| T0)), log: None,
        get_seat_state: Arc::new(|_| None), rotating_state_safe: Arc::new(rotating_state_safe), is_member_paused: Arc::new(|_, _| false), read_screen_pair: Arc::new(move |_, _, _| busy_pair()), env: HashMap::new(),
    };
    let gate = check_gate(&id_ctx, Some(&RosterMember { role: "supervisor".into(), engine: Some("agy".into()), hc_term: Some("t1".into()), ..Default::default() }), &CheckGateOpts::default());
    assert_eq!((gate.pass, gate.hold.as_deref(), gate.recognition_state.as_deref()), (false, Some("temporarily_busy"), Some("busy")));
    let id = enqueue_one(tmp.path(), "supervisor", T0);
    let reg = BTreeMap::from([("pty".into(), RegisteredChannel { channel: Arc::new(MockChannel::new("pty", &["screen"], true, "queued", "")), default_params: Map::new(), spool_cleaner: None })]);
    let cfg = EngineMailConfig { channels: vec!["pty".into()], retry_wait_ms: 10, max_fail_rounds: 3, ..Default::default() };
    let mut ctx = ChannelContext::new("agy", PayloadKind::MailNotify, "notify");
    ctx.seat = Some("supervisor".into()); ctx.terminal = Some("t1".into()); ctx.mail_ids = vec![id.clone()];
    for single_round in [true, true, true, true, false] {
        let (mut l, mut u, mut sl, mut rs) = (|| Ok(()), || Ok(()), |_: u64| {}, |_: &str, _: &str| busy_pair());
        let mut hooks = UnifiedLockHooks { lock: &mut l, unlock: &mut u, read_screen: Some(&mut rs), is_circuit_open: None, slash_probe: None, wait_receipt: None, sleep_fn: Some(&mut sl) };
        let res = run_unified_delivery_rounds(&ctx, &cfg, &reg, &UnifiedRoundsOpts { root: Some(tmp.path()), role: "supervisor", raw_command_channels: &[], single_round, now_ms: Some(T0 + 1_000) }, &mut hooks);
        assert!(!res.escalated && res.reason.as_deref() == Some("temporarily_busy"), "{res:?}");
    }
    let rec = read_mail(tmp.path(), "supervisor", &id).unwrap();
    assert_eq!((rec["state"].as_str(), rec["holdReason"].as_str(), rec.get("attempts").and_then(Value::as_u64).unwrap_or(0)), (Some("queued"), Some("temporarily_busy"), 0));
    let stuck = advance_stuck_letters(tmp.path(), T0 + 10_000_000, codinghub_mail::constants::StuckTimings { retry_ms: 1_000, escalate_ms: 5_000, unhandled_ms: 10_000 }, |_| ReminderOutcome { ok: true, via: "leader".into(), term: None, osc: None, osc_reason: None });
    assert!(stuck.escalated.is_empty() && stuck.dead.is_empty() && read_mail(tmp.path(), "supervisor", &id).unwrap()["state"] == "queued");
}

#[test]
fn i522_stuck_mail_reports_actual_wait_duration_and_osc_retry() {
    use codinghub_mail::steps::confirm::{advance_stuck_letters_with_osc, default_mail_stuck_reminder, format_stuck_when, OscWriteResult};
    const T0: i64 = 1_700_960_000_000;
    assert_eq!((format_stuck_when("escalated", Some(95_000)).as_str(), format_stuck_when("unhandled", Some(3_600_000)).as_str(), format_stuck_when("escalated", None).contains("30")), ("已等待 1 分 35 秒，暂停自动重传", "已等待 1 小时 未处置，已转入死信盒", false));
    let (tmp, timings, env) = (setup_roster_with_member("supervisor", "agy", "t1", ""), codinghub_mail::constants::StuckTimings { retry_ms: 30_000, escalate_ms: 5_000, unhandled_ms: 90_000 }, BTreeMap::new());
    for (r, id) in [("supervisor", enqueue_one(tmp.path(), "supervisor", T0)), ("leader", enqueue_one(tmp.path(), "leader", T0))] { transition_mail(tmp.path(), r, &id, map_from(json!({"holdReason":"no_input_box","holdSince":T0 + 2_000})), None).unwrap(); }
    let (osc_msgs, ok_osc) = (Arc::new(Mutex::new(Vec::<String>::new())), || OscWriteResult { ok: true, pid: None, via: None, reason: None });
    let (osc_c, osc_c2) = (Arc::clone(&osc_msgs), Arc::clone(&osc_msgs));
    let out1 = advance_stuck_letters_with_osc(tmp.path(), T0 + 7_000, timings, &env, |req| default_mail_stuck_reminder(tmp.path(), req, None, |_, m| { osc_c.lock().unwrap().push(m.to_string()); OscWriteResult { ok: false, pid: None, via: None, reason: Some("busy".into()) } }), None::<fn(&str, &str) -> OscWriteResult>);
    let body = codinghub_mail::mail::list_queue(tmp.path(), "leader").into_iter().find(|l| l["type"] == "mail_stuck").unwrap()["signed"].as_str().unwrap().to_string();
    assert!(out1.escalated.len() == 2 && body.contains("已等待 7 秒，暂停自动重传") && !body.contains("已满 30 分钟"), "{body}");
    let _ = advance_stuck_letters_with_osc(tmp.path(), T0 + 60_000, timings, &env, |req| default_mail_stuck_reminder(tmp.path(), req, None, |_, _| ok_osc()), Some(move |_: &str, m: &str| { osc_c2.lock().unwrap().push(m.to_string()); ok_osc() }));
    assert!(osc_msgs.lock().unwrap().iter().any(|m| m.contains("已等待 1 分钟，暂停自动重传") && !m.contains("已满 30 分钟")), "{:?}", osc_msgs.lock().unwrap());
    let id_h = enqueue_one(tmp.path(), "supervisor", T0);
    transition_mail(tmp.path(), "supervisor", &id_h, map_from(json!({"holdReason":"agent_mismatch","holdSince":T0})), None).unwrap();
    let _ = advance_stuck_letters_with_osc(tmp.path(), T0 + 5_400_000, timings, &env, |req| default_mail_stuck_reminder(tmp.path(), req, None, |_, _| ok_osc()), None::<fn(&str, &str) -> OscWriteResult>);
    assert!(codinghub_mail::mail::list_queue(tmp.path(), "leader").iter().filter_map(|l| l["signed"].as_str()).any(|b| b.contains("已等待 1 小时 30 分钟 未处置，已转入死信盒") && !b.contains("已满 60 分钟")));
}

#[test]
fn c1639_temporarily_busy_10m_notify_once_and_deliver_after_clear() {
    use codinghub_mail::steps::confirm::{advance_stuck_letters_with_osc, default_mail_stuck_reminder, format_stuck_when, OscWriteResult};
    use codinghub_mail::steps::screen::{ScreenPair, ScreenRec};
    const T0: i64 = 1_700_970_000_000;
    assert_eq!(format_stuck_when("temporarily_busy", None), "对方终端停在打分条，要人按一下");
    let (tmp, timings, env) = (setup_roster_with_member("supervisor", "agy", "t1", ""), codinghub_mail::constants::StuckTimings { retry_ms: 1_000, escalate_ms: 5_000, unhandled_ms: 10_000 }, BTreeMap::new());
    let id = enqueue_one(tmp.path(), "supervisor", T0);
    let reg = BTreeMap::from([("pty".into(), RegisteredChannel { channel: Arc::new(MockChannel::new("pty", &["screen"], true, "queued", "")), default_params: Map::new(), spool_cleaner: None })]);
    let cfg = EngineMailConfig { channels: vec!["pty".into()], retry_wait_ms: 10, max_fail_rounds: 3, ..Default::default() };
    let mut ctx = ChannelContext::new("agy", PayloadKind::MailNotify, "notify");
    ctx.seat = Some("supervisor".into()); ctx.terminal = Some("t1".into()); ctx.mail_ids = vec![id.clone()];
    let run_round = |now_ms: i64, state: &str, plain: &str, why: Option<&str>| {
        let (st, pl, wy) = (state.to_string(), plain.to_string(), why.map(str::to_string));
        let (mut l, mut u, mut sl) = (|| Ok(()), || Ok(()), |_: u64| {});
        let mut rs = move |_: &str, _: &str| ScreenPair { error: None, plain: pl.clone(), ansi: None, rec: ScreenRec { state: st.clone(), draft_text: String::new(), typed: false, mode: "plain".into() }, why: wy.clone() };
        let mut hooks = UnifiedLockHooks { lock: &mut l, unlock: &mut u, read_screen: Some(&mut rs), is_circuit_open: None, slash_probe: None, wait_receipt: None, sleep_fn: Some(&mut sl) };
        run_unified_delivery_rounds(&ctx, &cfg, &reg, &UnifiedRoundsOpts { root: Some(tmp.path()), role: "supervisor", raw_command_channels: &[], single_round: true, now_ms: Some(now_ms) }, &mut hooks)
    };
    let h = run_round(T0, "busy", "", Some("temporarily_busy"));
    assert_eq!(h.reason.as_deref(), Some("temporarily_busy"));
    let tick = |now_ms: i64| advance_stuck_letters_with_osc(tmp.path(), now_ms, timings, &env, |req| default_mail_stuck_reminder(tmp.path(), req, None, |_, _| OscWriteResult { ok: true, pid: None, via: None, reason: None }), None::<fn(&str, &str) -> OscWriteResult>);
    let s9 = tick(T0 + 9 * 60_000);
    assert!(s9.reminded.is_empty() && codinghub_mail::mail::list_queue(tmp.path(), "leader").is_empty());
    let s11 = tick(T0 + 11 * 60_000);
    let lq11 = codinghub_mail::mail::list_queue(tmp.path(), "leader");
    let body11 = lq11.first().and_then(|v| v["signed"].as_str()).unwrap_or("");
    let rec11 = read_mail(tmp.path(), "supervisor", &id).unwrap();
    assert!(s11.escalated.is_empty() && s11.dead.is_empty() && lq11.len() == 1 && body11.contains("对方终端停在打分条，要人按一下") && body11.contains("11 分钟"), "lq11={lq11:?}");
    assert_eq!((rec11["state"].as_str(), rec11["temporarilyBusyNotifiedAt"].as_i64()), (Some("queued"), Some(T0 + 11 * 60_000)));
    let s41 = tick(T0 + 41 * 60_000);
    assert!(s41.reminded.is_empty() && s41.escalated.is_empty() && s41.dead.is_empty() && codinghub_mail::mail::list_queue(tmp.path(), "leader").len() == 1);
    assert!(read_mail(tmp.path(), "supervisor", &id).unwrap()["state"] == "queued" && !tmp.path().join("work/mail/supervisor/dead").join(format!("{id}.json")).exists());
    let delivered = run_round(T0 + 42 * 60_000, "ready", "> \n", None);
    assert!(delivered.outcome == "queued" && delivered.reason.is_none() && !delivered.escalated, "{delivered:?}");
}

#[test]
fn i579_courier_hc_routes_paste_no_enter_and_rotate_keeps_retrying() {
    use codinghub_mail::channels::pty::{M1bPtyTerminal, PtyTerminal};
    use codinghub_mail::input::herdr::{encode_frame, FrameParser, KIND_DATA};
    use codinghub_mail::pty_lock::{paste_text_no_enter_sync, PasteOpts, PasteOutcome, RealHcRunner};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    // 1) Framed socket paste-no-enter path (success + early-close error with stage label).
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("herdr.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let seen_paste = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_paste_srv = Arc::clone(&seen_paste);
    let srv = std::thread::spawn(move || {
        // Conn 1: full framed handshake + paste.
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        while !buf.contains(&b'\n') {
            let n = s.read(&mut tmp).unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let nl = buf.iter().position(|&b| b == b'\n').unwrap();
        let rest = buf.split_off(nl + 1);
        let hello = json!({"jsonrpc":"2.0","id":0,"result":{"framed":true}});
        s.write_all(format!("{hello}\n").as_bytes()).unwrap();
        let mut parser = FrameParser::default();
        let mut pending = rest;
        let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(500)));
        loop {
            if !pending.is_empty() {
                for fr in parser.feed(&pending).unwrap() {
                    if fr.channel == 0 && fr.kind == KIND_DATA {
                        let msg: Value = serde_json::from_slice(&fr.payload).unwrap();
                        match msg["method"].as_str() {
                            Some("terminal.get") => {
                                let r = json!({"jsonrpc":"2.0","id":1,"result":{"cols":120,"rows":36}});
                                s.write_all(&encode_frame(0, KIND_DATA, r.to_string().as_bytes()))
                                    .unwrap();
                            }
                            Some("terminal.attach") => {
                                let r = json!({"jsonrpc":"2.0","id":2,"result":{"channel":7}});
                                s.write_all(&encode_frame(0, KIND_DATA, r.to_string().as_bytes()))
                                    .unwrap();
                            }
                            _ => {}
                        }
                    } else if fr.channel == 7 && fr.kind == KIND_DATA {
                        seen_paste_srv
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&fr.payload).into_owned());
                    } else if fr.channel == 7 && fr.kind == 2 {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }
                pending.clear();
            }
            match s.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => pending.extend_from_slice(&tmp[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                Err(_) => return,
            }
        }
    });
    let ok = paste_text_no_enter_sync(
        "t1",
        "hello-i579",
        &PasteOpts {
            socket_path: Some(&sock_path),
            timeout_ms: 2_000,
            settle_ms: 20,
            paste_fn: None,
        },
    );
    srv.join().unwrap();
    assert!(ok.ok, "expected framed paste ok: {ok:?}");
    assert_eq!(
        seen_paste.lock().unwrap().as_slice(),
        &["\u{1b}[200~hello-i579\u{1b}[201~".to_string()]
    );

    // 2) Missing socket reports explicit paste[connect] stage detail.
    let missing_sock = dir.path().join("nope.sock");
    let miss = paste_text_no_enter_sync(
        "t1",
        "hello-i579",
        &PasteOpts {
            socket_path: Some(&missing_sock),
            timeout_ms: 500,
            settle_ms: 20,
            paste_fn: None,
        },
    );
    assert!(!miss.ok);
    let err_msg = miss.error.unwrap_or_default();
    assert!(
        err_msg.starts_with("paste[connect]:"),
        "expected stage prefix, got: {err_msg}"
    );

    // 3) RealHcRunner intercepts `paste-no-enter` and never execs nonexistent `hc paste-no-enter`.
    let r = codinghub_mail::pty_lock::HcRunner::hc(
        &RealHcRunner,
        &["paste-no-enter".into(), "t1".into(), "   ".into()],
        1_000,
    );
    assert_eq!(r.status, 1);
    assert!(
        r.err.contains("empty"),
        "expected empty skip routed via paste_text_no_enter_sync, got: {r:?}"
    );

    // 4) CourierScreenTransport::hc routes `paste-no-enter` through `ctx.paste` (never execs `hc paste-no-enter`).
    let paste_calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let pc = Arc::clone(&paste_calls);
    let logs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let logs_c = Arc::clone(&logs);
    let tmp = setup_roster_with_member("supervisor", "agy", "t1", "sid-1");
    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()),
        hc: None,
        hc_timeout_ms: Some(1_000),
        hc_write_timeout_ms: Some(1_000),
        log: None,
        breaker: None,
        paste: Some(Arc::new(move |term, text| {
            pc.lock().unwrap().push((term.into(), text.into()));
            PasteOutcome {
                ok: false,
                skipped: false,
                reason: None,
                error: Some("paste[terminal.attach]: boom".into()),
                bytes: 0,
                cols: 0,
                rows: 0,
            }
        })),
        now: Some(Arc::new(|| 1_700_980_000_000)),
        sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None,
        channel_registry: None,
        mail_spec_override: None,
        get_seat_state: Arc::new(|_| None),
        saw_typed_input: Arc::new(|_, _| false),
        gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(|_, _, _| None),
        env: Some(HashMap::new()),
    });
    let mut hooks = ctx.runtime_hooks();
    hooks.log_sink = Arc::new(move |_, _, ev, f| {
        logs_c.lock().unwrap().push((ev.into(), f.reason.clone()));
    });
    // Call `deliver_system_now` through the real production CourierCtx path (with paste hook)
    // when the pane is idle via a fake screen runner would require overriding `get`/`read`,
    // so test `M1bPtyTerminal::paste_mail` directly for the `detail=` log format, AND test
    // `CourierScreenTransport::hc` interception by wiring a `paste` hook via `hc_runner` in
    // `run_courier_tick` below.
    let mut ch_ctx_detail = ChannelContext::new("agy", PayloadKind::MailNotify, "hi");
    ch_ctx_detail.project_root = Some(tmp.path().to_path_buf());
    ch_ctx_detail.role = Some("supervisor".into());
    ch_ctx_detail.seat = Some("supervisor".into());
    ch_ctx_detail.terminal = Some("t1".into());
    struct FailPasteHc;
    impl codinghub_mail::pty_lock::HcRunner for FailPasteHc {
        fn hc(&self, args: &[String], _timeout_ms: u64) -> codinghub_mail::hc::HcResult {
            match args.first().map(String::as_str) {
                Some("get") => codinghub_mail::hc::HcResult {
                    status: 0,
                    out: json!({"state":"live","status":{"state":"idle"}}).to_string(),
                    err: String::new(),
                    error: None,
                },
                Some("read") => codinghub_mail::hc::HcResult {
                    status: 0,
                    out: json!({"complete":true,"how":"screen","text":format!("{}\n>\n{}", "─".repeat(16), "─".repeat(16))}).to_string(),
                    err: String::new(),
                    error: None,
                },
                Some("paste-no-enter") => codinghub_mail::hc::HcResult {
                    status: 1,
                    out: String::new(),
                    err: "paste[terminal.attach]: boom".into(),
                    error: Some("paste[terminal.attach]: boom".into()),
                },
                _ => codinghub_mail::hc::HcResult {
                    status: 0,
                    out: String::new(),
                    err: String::new(),
                    error: None,
                },
            }
        }
    }
    ch_ctx_detail.hc_runner = Some(codinghub_mail::channel::HcHook(Arc::new(FailPasteHc)));
    let rec = M1bPtyTerminal::new(hooks).paste_mail(&ch_ctx_detail, "t1", "agy", "hello");
    assert!(!rec.ok);
    assert!(
        logs.lock()
            .unwrap()
            .iter()
            .any(|(ev, reason)| ev == "paste_verify_failed"
                && reason.contains("detail=paste[terminal.attach]: boom")),
        "expected detail in paste_verify_failed log, got: {:?}",
        logs.lock().unwrap()
    );

    // 4b) Real production `deliver_system_now` with `ctx.paste` set: `CourierScreenTransport::hc`
    //     intercepts `paste-no-enter` and routes it into `ctx.paste` instead of spawning `hc`.
    let rot_live_id = enqueue_mail(
        tmp.path(),
        &EnqueueMailRequest {
            from: "rotate".to_string(),
            to: "supervisor".to_string(),
            signed: "[会话新生] route test".to_string(),
            msg_type: Some("rotate_first_sentence".to_string()),
            urgent: true,
            ..Default::default()
        },
    )
    .unwrap()
    .id;
    let hc_seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let hc_seen_c = Arc::clone(&hc_seen);
    let mut ctx_live = ctx.clone();
    ctx_live.hc = Some(Arc::new(move |args: &[String], _timeout_ms: u64| {
        hc_seen_c.lock().unwrap().push(args.to_vec());
        match args.first().map(String::as_str) {
            Some("get") => codinghub_mail::hc::HcResult {
                status: 0,
                out: json!({"state":"live","status":{"state":"idle"}}).to_string(),
                err: String::new(),
                error: None,
            },
            Some("read") => codinghub_mail::hc::HcResult {
                status: 0,
                out: json!({"complete":true,"how":"screen","text":format!("{}\n>\n{}", "─".repeat(16), "─".repeat(16))}).to_string(),
                err: String::new(),
                error: None,
            },
            _ => codinghub_mail::hc::HcResult {
                status: 0,
                out: String::new(),
                err: String::new(),
                error: None,
            },
        }
    }));
    ctx_live.mail_spec_override = Some(Arc::new(|_| {
        Some(EngineMailConfig {
            channels: vec!["pty".into()],
            retry_wait_ms: 10,
            max_fail_rounds: 2,
            ..Default::default()
        })
    }));
    let now_tick = Arc::new(std::sync::atomic::AtomicI64::new(1_700_980_000_000));
    let now_tick_c = Arc::clone(&now_tick);
    ctx_live.now = Some(Arc::new(move || {
        now_tick_c.fetch_add(100, std::sync::atomic::Ordering::SeqCst)
    }));
    let _ = deliver_system_now(
        &ctx_live,
        "supervisor",
        "[会话新生] route test",
        &DeliverSystemNowOpts {
            await_ms: 300,
            from: "rotate".into(),
            msg_type: Some("rotate_first_sentence".into()),
            engine: Some("agy".into()),
            term: Some("t1".into()),
            enqueued_id: Some(rot_live_id.clone()),
            ..Default::default()
        },
    );
    assert!(
        !paste_calls.lock().unwrap().is_empty(),
        "expected CourierScreenTransport::hc to route paste-no-enter into ctx.paste"
    );
    assert!(
        hc_seen
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.first().map(String::as_str) != Some("paste-no-enter")),
        "hc must never receive fake subcommand paste-no-enter: {:?}",
        hc_seen.lock().unwrap()
    );
    // Also verify real `deliver_system_now` with `rotate_first_sentence` keeps state=queued (not escalated).
    let rec_live = read_mail(tmp.path(), "supervisor", &rot_live_id).unwrap();
    assert_eq!(rec_live["state"], "queued", "rotate_first_sentence must remain queued: {rec_live}");

    // 5) `rotate_first_sentence` keeps retrying past max_fail_rounds=3 without escalating;
    //    ordinary mail still escalates at 3 failures.
    let tmp2 = setup_roster_with_member("supervisor2", "agy", "t2", "sid-2");
    let rot_id = enqueue_mail(
        tmp2.path(),
        &EnqueueMailRequest {
            from: "rotate".to_string(),
            to: "supervisor2".to_string(),
            signed: "[会话新生] test".to_string(),
            msg_type: Some("rotate_first_sentence".to_string()),
            urgent: true,
            ..Default::default()
        },
    )
    .unwrap()
    .id;
    let norm_id = enqueue_mail(
        tmp2.path(),
        &EnqueueMailRequest {
            from: "leader".to_string(),
            to: "supervisor2".to_string(),
            signed: "ordinary".to_string(),
            ..Default::default()
        },
    )
    .unwrap()
    .id;
    let cfg = EngineMailConfig {
        channels: vec!["pty".into()],
        retry_wait_ms: 10,
        max_fail_rounds: 3,
        ..Default::default()
    };
    let fail_reg = BTreeMap::from([(
        "pty".into(),
        RegisteredChannel {
            channel: Arc::new(MockChannel::new("pty", &["screen"], false, "failed", "paste_failed")),
            default_params: Map::new(),
            spool_cleaner: None,
        },
    )]);
    let mut rctx = ChannelContext::new("agy", PayloadKind::MailNotify, "notify");
    rctx.seat = Some("supervisor2".into());
    rctx.terminal = Some("t2".into());
    rctx.mail_ids = vec![rot_id.clone()];
    rctx.is_rotate_first_sentence = true;
    let mut rot_cfg = cfg.clone();
    rot_cfg.max_fail_rounds = u32::MAX;
    for round in 0..4 {
        let (mut l, mut u, mut sl) = (|| Ok(()), || Ok(()), |_: u64| {});
        let mut hooks = UnifiedLockHooks {
            lock: &mut l,
            unlock: &mut u,
            read_screen: None,
            is_circuit_open: None,
            slash_probe: None,
            wait_receipt: None,
            sleep_fn: Some(&mut sl),
        };
        let out = run_unified_delivery_rounds(
            &rctx,
            &rot_cfg,
            &fail_reg,
            &UnifiedRoundsOpts {
                root: Some(tmp2.path()),
                role: "supervisor2",
                raw_command_channels: &[],
                single_round: true,
                now_ms: Some(1_700_980_000_000 + round * 1_000),
            },
            &mut hooks,
        );
        assert!(!out.escalated, "rotate round {round} must not escalate: {out:?}");
    }
    assert_eq!(
        read_mail(tmp2.path(), "supervisor2", &rot_id).unwrap()["state"],
        "queued"
    );
    // Ordinary control escalates at 3.
    let mut nctx = ChannelContext::new("agy", PayloadKind::MailNotify, "notify");
    nctx.seat = Some("supervisor2".into());
    nctx.terminal = Some("t2".into());
    nctx.mail_ids = vec![norm_id.clone()];
    for round in 0..3 {
        let (mut l, mut u, mut sl) = (|| Ok(()), || Ok(()), |_: u64| {});
        let mut hooks = UnifiedLockHooks {
            lock: &mut l,
            unlock: &mut u,
            read_screen: None,
            is_circuit_open: None,
            slash_probe: None,
            wait_receipt: None,
            sleep_fn: Some(&mut sl),
        };
        let _ = run_unified_delivery_rounds(
            &nctx,
            &cfg,
            &fail_reg,
            &UnifiedRoundsOpts {
                root: Some(tmp2.path()),
                role: "supervisor2",
                raw_command_channels: &[],
                single_round: true,
                now_ms: Some(1_700_980_000_000 + round * 1_000),
            },
            &mut hooks,
        );
    }
    assert_eq!(
        read_mail(tmp2.path(), "supervisor2", &norm_id).unwrap()["state"],
        "escalated"
    );
}


