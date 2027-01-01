//! C1516 item 2: the production delivery loop's project selection
//! (`registered_roots`), cross-round idempotency, and post-restart
//! in-flight recovery — all against real mail files on disk. The only
//! fake sits at the `hc` boundary; delivery counting happens at the
//! public `MailChannel` extension point.

use codinghub_core::courier_loop::registered_roots;
use codinghub_mail::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel,
};
use codinghub_mail::config::EngineMailConfig;
use codinghub_mail::constants::letter_marker;
use codinghub_mail::flow::{
    build_courier_ctx, recover_in_flight, run_courier_tick, CourierCtx, CourierCtxOpts,
};
use codinghub_mail::hc::HcResult;
use codinghub_mail::mail::{enqueue_mail, read_mail, transition_mail, EnqueueMailRequest};
use codinghub_mail::steps::dispatch::{rotating_state_safe, RegisteredChannel};
use serde_json::{json, Map};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

const T0: i64 = 1_700_000_000_000;

struct CountingChannel {
    calls: Arc<AtomicUsize>,
}

impl MailChannel for CountingChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "count-chan",
            needs: &[],
        }
    }
    fn probe(&self, _ctx: &ChannelContext) -> ChannelProbe {
        ChannelProbe::available()
    }
    fn deliver(&self, _ctx: &ChannelContext) -> ChannelOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ChannelOutcome::delivered("count-chan", Some(json!({ "ok": true })))
    }
    fn idle(&self, _ctx: &ChannelContext) -> Option<bool> {
        Some(true)
    }
}

fn ok(out: &str) -> HcResult {
    HcResult {
        status: 0,
        out: out.to_string(),
        err: String::new(),
        error: None,
    }
}

fn live_hc_json(term: &str) -> String {
    json!({
        "name": term,
        "address": term,
        "state": "live",
        "agent": "claude",
        "status": { "state": "idle", "app": "claude" },
        "labels": {}
    })
    .to_string()
}

fn render_empty_box() -> String {
    let rule = "─".repeat(8);
    format!("{rule}\n❯\n{rule}")
}

fn make_ctx(root: &Path, calls: Arc<AtomicUsize>, now_ms: i64, history: String) -> CourierCtx {
    let mut reg: BTreeMap<String, RegisteredChannel> = BTreeMap::new();
    reg.insert(
        "count-chan".into(),
        RegisteredChannel {
            channel: Arc::new(CountingChannel { calls }) as Arc<dyn MailChannel>,
            default_params: Map::new(),
            spool_cleaner: None,
        },
    );
    // Advancing fake clock so production wait loops stay deadline-bounded.
    let clock = Arc::new(AtomicI64::new(now_ms));
    let now_clock = Arc::clone(&clock);
    build_courier_ctx(CourierCtxOpts {
        root: Some(root.to_path_buf()),
        hc: Some(Arc::new(move |args: &[String], _ms: u64| {
            match args.first().map(String::as_str) {
                Some("get") => {
                    let term = args.get(1).map(String::as_str).unwrap_or("t1");
                    ok(&live_hc_json(term))
                }
                Some("read") => {
                    let text = if args.iter().any(|a| a == "--lines") {
                        history.clone()
                    } else {
                        render_empty_box()
                    };
                    ok(&json!({ "text": text, "complete": true }).to_string())
                }
                _ => ok("{}"),
            }
        })),
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: None,
        breaker: None,
        paste: None,
        now: Some(Arc::new(move || now_clock.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(move |ms: u64| {
            clock.fetch_add(ms as i64, Ordering::SeqCst);
        })),
        mail_stuck_remind: None,
        channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_eng: &str| {
            Some(EngineMailConfig {
                channels: vec!["count-chan".into()],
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
    })
}

fn setup_project(root: &Path) {
    fs::create_dir_all(root.join("ledger")).unwrap();
    fs::write(
        root.join("ledger/roster.md"),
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
}

fn enqueue_task(root: &Path, signed: &str, now: i64) -> String {
    enqueue_mail(
        root,
        &EnqueueMailRequest {
            from: "leader".into(),
            to: "supervisor".into(),
            msg_type: Some("task".into()),
            signed: signed.into(),
            now: Some(now),
            ..Default::default()
        },
    )
    .expect("enqueue")
    .id
}

#[test]
fn item2_delivery_loop_registered_only_idempotent_and_restart_safe() {
    let base = TempDir::new().unwrap();
    let proj_a: PathBuf = base.path().join("proj-a");
    let proj_b: PathBuf = base.path().join("proj-b");
    setup_project(&proj_a);
    // proj-b is a fully-formed project (roster + queue) that is simply
    // never registered: the loop must never scan or deliver it.
    setup_project(&proj_b);

    let projects_file: PathBuf = base.path().join("projects.json");
    fs::write(
        &projects_file,
        json!({
            "version": 2,
            "projects": [{ "dir": proj_a.to_string_lossy().into_owned() }]
        })
        .to_string(),
    )
    .unwrap();
    let env: HashMap<String, String> = HashMap::from([
        (
            "CODINGHUB_PROJECTS_FILE".to_string(),
            projects_file.to_string_lossy().into_owned(),
        ),
        (
            "HOME".to_string(),
            base.path().join("home").to_string_lossy().into_owned(),
        ),
    ]);

    // The loop's project selection is exactly the registered project.
    let roots = registered_roots(&env, &proj_b);
    assert_eq!(roots.len(), 1, "only the registered project: {roots:?}");
    assert_eq!(
        fs::canonicalize(&roots[0]).unwrap(),
        fs::canonicalize(&proj_a).unwrap()
    );

    let letter_a = enqueue_task(&proj_a, "[from: leader] for A", T0);
    let letter_b = enqueue_task(&proj_b, "[from: leader] for B", T0);

    // One dispatch round over exactly the registered roots (the same
    // selection `spawn_delivery_loop` performs each tick).
    let calls_a = Arc::new(AtomicUsize::new(0));
    for root in &roots {
        let ctx = make_ctx(root, Arc::clone(&calls_a), T0 + 60_000, String::new());
        let tick = run_courier_tick(&ctx);
        assert!(tick.skipped.is_none(), "tick skipped: {:?}", tick.skipped);
    }
    assert_eq!(calls_a.load(Ordering::SeqCst), 1, "A delivered exactly once");
    let rec_a = read_mail(&proj_a, "supervisor", &letter_a).expect("A letter");
    assert!(
        rec_a["notifiedAt"].as_i64().unwrap_or(0) > 0,
        "A letter notified: {rec_a}"
    );
    let notified_at_a = rec_a["notifiedAt"].as_i64().unwrap();

    // Unregistered project B was never scanned or delivered.
    let rec_b = read_mail(&proj_b, "supervisor", &letter_b).expect("B letter");
    assert_eq!(rec_b["state"], json!("queued"), "B untouched: {rec_b}");
    assert_eq!(
        rec_b["notifiedAt"].as_i64().unwrap_or(0),
        0,
        "B must not be delivered: {rec_b}"
    );

    // Second round (fresh ctx, as after a loop restart): the same letter
    // is not delivered again.
    let ctx2 = make_ctx(&proj_a, Arc::clone(&calls_a), T0 + 120_000, String::new());
    let tick2 = run_courier_tick(&ctx2);
    assert_eq!(
        calls_a.load(Ordering::SeqCst),
        1,
        "cross-round delivery must be exactly once"
    );
    for role in &tick2.roles {
        assert!(
            !role.notified.contains(&letter_a),
            "round 2 must not re-notify: {role:?}"
        );
    }
    let rec_a2 = read_mail(&proj_a, "supervisor", &letter_a).expect("A letter");
    assert_eq!(
        rec_a2["notifiedAt"].as_i64(),
        Some(notified_at_a),
        "notification stamp must not move on round 2"
    );

    // Restart recovery: a letter left mid-flight (`sending`, stale file)
    // whose marker is already in terminal history is reconciled to
    // delivered WITHOUT a second channel delivery.
    let letter_a2 = enqueue_task(&proj_a, "[from: leader] half-sent", T0 + 2);
    let mut p = Map::new();
    p.insert("state".into(), json!("sending"));
    transition_mail(&proj_a, "supervisor", &letter_a2, p, None)
        .expect("sending transition")
        .expect("letter exists");
    let qpath = proj_a
        .join("work/mail/supervisor/queue")
        .join(format!("{letter_a2}.json"));
    let stale = UNIX_EPOCH + Duration::from_millis((T0 - 600_000) as u64);
    fs::File::options()
        .write(true)
        .open(&qpath)
        .unwrap()
        .set_modified(stale)
        .unwrap();

    let marker = letter_marker(&letter_a2);
    // Delivery evidence must sit above the last prompt row in history.
    let history = format!("earlier terminal output\n{marker}\n❯ ");
    let calls_restart = Arc::new(AtomicUsize::new(0));
    let ctx3 = make_ctx(&proj_a, Arc::clone(&calls_restart), T0 + 1_000_000, history);
    let outcome = recover_in_flight(&ctx3);
    assert!(
        outcome.notified.contains(&letter_a2),
        "stale sending letter with history marker must reconcile: {outcome:?}"
    );
    assert_eq!(
        calls_restart.load(Ordering::SeqCst),
        0,
        "recovery must not re-deliver through any channel"
    );
    let rec_mid = read_mail(&proj_a, "supervisor", &letter_a2).expect("recovered letter");
    // Notified-but-unread semantics: state stays `queued` with the
    // notification stamp set (repeat reminders until read, by design).
    assert_eq!(
        rec_mid["state"].as_str(),
        Some("queued"),
        "recovered letter ends notified-unread: {rec_mid}"
    );
    assert_eq!(rec_mid["holdReason"], json!(null), "{rec_mid}");
    assert!(
        rec_mid["notifiedAt"].as_i64().unwrap_or(0) > 0,
        "recovered letter carries the notification stamp: {rec_mid}"
    );
    assert!(
        !outcome.requeued.contains(&letter_a2),
        "recovered letter must not be requeued for re-send: {outcome:?}"
    );

    // A post-restart tick also leaves it alone.
    let _ = run_courier_tick(&ctx3);
    assert_eq!(calls_restart.load(Ordering::SeqCst), 0);
}
