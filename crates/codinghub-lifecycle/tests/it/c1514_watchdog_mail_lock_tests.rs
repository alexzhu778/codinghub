//! C1514 special tests:
//! 1. Real `watchdog::save_ledger` writes all five watchdog anomalies
//!    (`down`/`broken`/`survivor`/`rss`/`false_idle`); the mail gate
//!    (`read_watchdog_anomaly` + `check_gate`) reads them back, holds
//!    normal letters, and lets watchdog knock letters through — a
//!    mixed queue is held as a whole, so only a knock-only queue is
//!    delivered while the normal letter stays.
//! 2. Revive lock mutual exclusion inside one process: two threads
//!    racing `acquire_revive_lock` for the same seat produce exactly
//!    one winner; after a takeover the old holder's
//!    `renew`/`release`/`Drop` never touch the successor's lock
//!    (per-acquisition token + pid check), and proven PID reuse
//!    (`startTime` mismatch) makes a fresh-looking lock take-overable.
//! 3. `parse_waiting_until_ms` accepts every spelling the legacy JS
//!    regex `^\s*(?:-\s*)?\*{0,2}(?:waiting_until|eta)\*{0,2}\s*[:：]`
//!    allows, including bold keys and the full-width colon.

use codinghub_lifecycle::revive::{acquire_revive_lock, acquire_revive_lock_with};
use codinghub_lifecycle::watchdog::{
    load_ledger, member_state_mut, parse_waiting_until_ms, save_ledger, WatchdogLedger,
};
use codinghub_mail::hc::HcResult;
use codinghub_mail::steps::dispatch::rotating_state_safe;
use codinghub_mail::steps::identity::{
    check_gate, read_watchdog_anomaly, reset_terminal_circuit_breakers, CheckGateOpts, IdentityCtx,
    TerminalBreakerStore,
};
use codinghub_project::roster::RosterMember;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex};

fn test_env(home: &Path) -> HashMap<String, String> {
    HashMap::from([
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("HOME".to_string(), home.to_string_lossy().into_owned()),
    ])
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

fn gate_ctx(root: PathBuf) -> IdentityCtx {
    IdentityCtx {
        root: Some(root),
        hc: Some(Arc::new(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "read" {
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
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        now: None,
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
    }
}

/// §1: every watchdog anomaly written by the real `save_ledger` is
/// read back by the mail office and drives the D2 delivery gate.
#[test]
fn watchdog_anomalies_via_save_ledger_hold_normal_letters_but_pass_knock() {
    // (member machine patch, expected anomaly, expected gate hold)
    let cases: Vec<(Map<String, Value>, &'static str)> = vec![
        (Map::from_iter([("st".into(), json!("down"))]), "down"),
        (Map::from_iter([("st".into(), json!("broken"))]), "broken"),
        (Map::from_iter([("st".into(), json!("survivor"))]), "survivor"),
        (
            Map::from_iter([
                ("st".into(), json!("working")),
                ("rssWarned".into(), json!(true)),
            ]),
            "rss",
        ),
        (
            Map::from_iter([
                ("st".into(), json!("working")),
                ("falseIdleMtimeMs".into(), json!(1_700_000_000_000_i64)),
            ]),
            "false_idle",
        ),
        // healFailures > 0 is the other spelling of "down".
        (
            Map::from_iter([
                ("st".into(), json!("working")),
                ("healFailures".into(), json!(2)),
            ]),
            "down",
        ),
    ];

    for (patch, expected) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let env = test_env(&root.join("home"));
        let ledger_path = root.join("work/status/watchdog.md");

        // Real writer: lifecycle `save_ledger` (no hand-written fixture).
        let mut ledger = WatchdogLedger::default();
        {
            let slot = member_state_mut(&mut ledger.machine, "supervisor");
            let obj = slot.as_object_mut().expect("member slot object");
            for (k, v) in &patch {
                obj.insert(k.clone(), v.clone());
            }
        }
        save_ledger(&ledger, &ledger_path, Some(&env)).expect("save_ledger");

        // Lifecycle's own reader round-trips the same file.
        let loaded = load_ledger(&ledger_path);
        assert_eq!(
            loaded.machine["members"]["supervisor"]["st"],
            patch["st"],
            "load_ledger round-trip for {expected}"
        );

        // Mail reader (the cross-crate pair under test).
        assert_eq!(
            read_watchdog_anomaly(&root, "supervisor"),
            Some(expected),
            "read_watchdog_anomaly for {expected}"
        );
        assert_eq!(read_watchdog_anomaly(&root, "leader"), None);

        reset_terminal_circuit_breakers(Some(&root));
        let ctx = gate_ctx(root.clone());
        let member = RosterMember {
            role: "supervisor".into(),
            engine: Some("claude".into()),
            hc_term: Some("t1".into()),
            ..Default::default()
        };
        let normal = json!({"id": "L1", "from": "leader", "type": "task"});
        let knock =
            json!({"id": "L2", "from": "watchdog", "type": "watchdog_inquiry", "system": true});
        let expected_hold = format!("watchdog_{expected}");

        // Normal letter: held by the watchdog gate.
        let gate_normal = check_gate(
            &ctx,
            Some(&member),
            &CheckGateOpts {
                system_only: false,
                letters: Some(std::slice::from_ref(&normal)),
                require_screen: false,
            },
        );
        assert!(
            !gate_normal.pass && gate_normal.hold.as_deref() == Some(expected_hold.as_str()),
            "{expected}: normal letter must be held, got {gate_normal:?}"
        );

        // Knock letter alone: exempt, passes.
        let gate_knock = check_gate(
            &ctx,
            Some(&member),
            &CheckGateOpts {
                system_only: false,
                letters: Some(std::slice::from_ref(&knock)),
                require_screen: false,
            },
        );
        assert!(gate_knock.pass, "{expected}: knock must pass, got {gate_knock:?}");

        // Mixed queue: the batch is held as a whole (all-knock is the
        // exemption), so the normal letter stays queued and the knock
        // is not delivered ahead of it either.
        let gate_mixed = check_gate(
            &ctx,
            Some(&member),
            &CheckGateOpts {
                system_only: false,
                letters: Some(&[normal, knock]),
                require_screen: false,
            },
        );
        assert!(
            !gate_mixed.pass && gate_mixed.hold.as_deref() == Some(expected_hold.as_str()),
            "{expected}: mixed queue must be held, got {gate_mixed:?}"
        );
    }
}

/// Builds a fake `/proc/<pid>/stat` whose field 22 (starttime, index
/// 19 after the comm field) is `starttime`.
fn fake_stat(pid: i64, starttime: &str) -> String {
    let mut fields: Vec<&str> = vec!["S"];
    fields.extend(vec!["0"; 18]);
    fields.push(starttime);
    format!("{pid} (fake) {}", fields.join(" "))
}

fn write_fake_proc(proc_root: &Path, pid: i64, starttime: &str) {
    let pdir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&pdir).expect("mkdir fake proc");
    std::fs::write(pdir.join("stat"), fake_stat(pid, starttime)).expect("write stat");
}

fn read_owner(root: &Path, role: &str) -> Value {
    let path = root
        .join("work/runtime")
        .join(format!(".revive-{role}.lock/owner.json"));
    serde_json::from_str(&std::fs::read_to_string(&path).expect("owner.json")).expect("owner json")
}

/// §2a: same process, same pid — a second acquire (even from another
/// thread) is refused while the first holder is alive and fresh.
#[test]
fn revive_lock_same_process_threads_are_mutually_exclusive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();

    // Sequential: same pid, second call refused, owner untouched.
    let first = acquire_revive_lock(Some(&root), Some("leader"), 180_000);
    assert!(first.acquired);
    let owner_before = read_owner(&root, "leader");
    let token_before = owner_before["token"].as_str().expect("token stamped");
    assert!(!token_before.is_empty());
    let second = acquire_revive_lock(Some(&root), Some("leader"), 180_000);
    assert!(!second.acquired, "same-process second acquire must refuse");
    assert_eq!(second.holder_pid, Some(std::process::id() as i64));
    assert_eq!(read_owner(&root, "leader"), owner_before);
    drop(second);
    assert_eq!(read_owner(&root, "leader"), owner_before);
    drop(first);
    assert!(
        !root.join("work/runtime/.revive-leader.lock").exists(),
        "owner drop removes its own lock"
    );

    // Concurrent: two threads released by one barrier — exactly one wins.
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        let root = root.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let lock = acquire_revive_lock(Some(&root), Some("supervisor"), 180_000);
            let acquired = lock.acquired;
            // Hold briefly so the loser's attempt overlaps the win.
            std::thread::sleep(std::time::Duration::from_millis(300));
            acquired
        }));
    }
    let results: Vec<bool> = handles.into_iter().map(|h| h.join().expect("thread")).collect();
    assert_eq!(
        results.iter().filter(|a| **a).count(),
        1,
        "exactly one thread acquires, got {results:?}"
    );
}

/// §2b: after a takeover (stale or PID-reuse), the old holder's
/// `renew`/`release`/`Drop` never modify the successor's lock.
#[test]
fn revive_lock_taken_over_holder_cannot_touch_successor_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let proc_root = root.join("proc");
    write_fake_proc(&proc_root, 424242, "11111");

    let mut first = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        1000,
        424242,
        &proc_root,
    );
    assert!(first.acquired);
    let owner1 = read_owner(&root, "leader");
    assert_eq!(owner1["pid"], json!(424242));
    assert_eq!(owner1["startTime"], json!("11111"));
    let token1 = owner1["token"].as_str().expect("token1").to_string();
    assert!(!token1.is_empty());

    // Same pid again (other thread/call): refused even though holder == pid.
    let same_pid = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        1100,
        424242,
        &proc_root,
    );
    assert!(!same_pid.acquired);
    assert_eq!(same_pid.holder_pid, Some(424242));
    drop(same_pid);
    assert_eq!(read_owner(&root, "leader")["token"], json!(token1));

    // renew while still owner: same token, fresh ts, still ours.
    first.renew();
    let renewed = read_owner(&root, "leader");
    assert_eq!(renewed["token"], json!(token1));
    assert_eq!(renewed["pid"], json!(424242));

    // PID reuse: pid 424242 now belongs to a new process (different
    // starttime). Even though timestamps look fresh, the recorded
    // holder is gone — takeover succeeds.
    write_fake_proc(&proc_root, 424242, "22222");
    let second = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        1100,
        777,
        &proc_root,
    );
    assert!(second.acquired, "PID-reuse takeover must succeed");
    let owner2 = read_owner(&root, "leader");
    assert_eq!(owner2["pid"], json!(777));
    let token2 = owner2["token"].as_str().expect("token2").to_string();
    assert_ne!(token1, token2);

    // Old holder renew/release: successor's owner.json is byte-stable.
    first.renew();
    assert_eq!(read_owner(&root, "leader"), owner2);
    first.release();
    assert_eq!(read_owner(&root, "leader"), owner2);
    drop(first);
    assert_eq!(read_owner(&root, "leader"), owner2);
    drop(second);
    assert!(
        !root.join("work/runtime/.revive-leader.lock").exists(),
        "successor release (drop) removes the lock"
    );

    // Drop path: holder A is stale-taken-over by B; dropping A
    // without release must not delete B's lock.
    let a = acquire_revive_lock_with(
        Some(&root),
        Some("supervisor"),
        180_000,
        1000,
        424242,
        &proc_root,
    );
    assert!(a.acquired);
    let b = acquire_revive_lock_with(
        Some(&root),
        Some("supervisor"),
        180_000,
        1000 + 180_001,
        888,
        &proc_root,
    );
    assert!(b.acquired, "stale takeover");
    let owner_b = read_owner(&root, "supervisor");
    assert_eq!(owner_b["pid"], json!(888));
    drop(a);
    assert_eq!(
        read_owner(&root, "supervisor"),
        owner_b,
        "old holder Drop must leave successor lock intact"
    );
    drop(b);
    assert!(!root
        .join("work/runtime/.revive-supervisor.lock")
        .exists());
}

/// §3: every spelling the legacy regex allows parses; near-misses don't.
#[test]
fn parse_waiting_until_ms_legacy_spellings() {
    let anchor: i64 = 1_767_243_600_000;
    let expected = Some(anchor + 30 * 60_000);
    let cases = [
        "waiting_until: +30m",
        "- waiting_until: +30m",
        "**waiting_until**: +30m",
        "- **waiting_until**: +30m",
        "*waiting_until*: +30m",
        "**waiting_until**:+30m",
        "waiting_until：+30m",
        "- **waiting_until**：+30m",
        "eta: +30m",
        "**eta**: +30m",
        "- eta：+30m",
        "  waiting_until: +30m  ",
        "**waiting_until** : +30m",
        "# 状态\n\n- **waiting_until**: +30m\n",
        "---\nwaiting_until: +30m\n备注: 其他",
    ];
    for text in cases {
        assert_eq!(
            parse_waiting_until_ms(text, anchor),
            expected,
            "spelling {text:?}"
        );
    }

    // Relative units and HH:MM / date-only keep their existing semantics.
    assert_eq!(
        parse_waiting_until_ms("**waiting_until**: +2h", anchor),
        Some(anchor + 2 * 3_600_000)
    );
    let today = parse_waiting_until_ms("waiting_until: 23:59", anchor).expect("HH:MM today");
    assert!(today >= anchor && today < anchor + 86_400_000);
    let date_only =
        parse_waiting_until_ms("- **waiting_until**: 2027-06-15", anchor).expect("date-only");
    {
        use chrono::TimeZone;
        let rendered = chrono::Local
            .timestamp_millis_opt(date_only)
            .single()
            .expect("local datetime")
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert_eq!(rendered, "2027-06-15 00:00", "date-only reads as local midnight");
    }

    // Near-misses the anchored legacy regex rejects.
    for text in [
        "***waiting_until***: +30m",
        "waiting_until +30m",
        "xwaiting_until: +30m",
        "note: waiting_until: +30m",
    ] {
        assert_eq!(
            parse_waiting_until_ms(text, anchor),
            None,
            "near-miss {text:?}"
        );
    }
}
