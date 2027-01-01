//! C1514 §2 cross-library round-trip tests: for every file that one
//! crate writes and another reads, exercise the *real* writer and
//! the *real* reader (no hand-written fixture bytes).
//!
//! Pairs covered:
//! - `work/status/watchdog.md` — lifecycle `save_ledger` → mail
//!   `read_watchdog_anomaly` (+ lifecycle `load_ledger`)
//! - `<seat>/.rotate.lock` — lifecycle `write_rotate_lock` →
//!   lifecycle/core `read_rotate_lock` (+ watchdog wrapper)
//! - `work/status/<seat>.hold` — external touch (existence flag, no
//!   writer function exists in-tree) → project `is_member_paused`
//! - `work/status/mail-stuck.json` — mail `save_mail_stuck_ledger` →
//!   mail `read_stuck_ledger` (core's pane builder consumes the same
//!   `reminders[].event/at/ids` fields; asserted on the raw file)
//! - mail letters — lifecycle `enqueue_mail_record` → mail
//!   `read_mail`, and mail-side transition read back via lifecycle
//!   `read_mail_record`
//! - mail log — mail `append_mail_log` → mail `read_mail_log_entries`
//! - `work/subcli/jobs/<id>/meta.json` — subcli `write_job_meta` →
//!   subcli `read_job_meta` / `list_all_job_metas`
//! - `rotate-settings.json` — lifecycle `write_rotate_settings` →
//!   lifecycle `read_rotate_settings`
//! - `.revive-<role>.lock/owner.json` — lifecycle
//!   `acquire_revive_lock_with` → `ReviveLock::owner` + raw owner file
//! - `.deliver.lock` — mail `acquire_deliver_lock` →
//!   `read_deliver_lock` / token-checked `release_deliver_lock`
//! - `work/runtime/rotate-overlimit.json` — project
//!   `update_rotate_overlimit_state` → `read_rotate_overlimit_state`

use codinghub_lifecycle::revive::acquire_revive_lock_with;
use codinghub_lifecycle::rotate::lock::{
    delete_rotate_lock, enqueue_mail_record, read_mail_record, read_rotate_lock,
    strict_read_rotate_lock, transition_mail_checked, write_rotate_lock, EnqueueMailReq,
};
use codinghub_lifecycle::rotate_config::{read_rotate_settings, write_rotate_settings};
use codinghub_lifecycle::watchdog::{
    load_ledger, member_state_mut, read_rotate_lock as watchdog_read_rotate_lock, save_ledger,
    WatchdogLedger,
};
use codinghub_mail::mail::{
    append_mail_log, read_mail, read_mail_log_entries, LogFields,
};
use codinghub_mail::steps::confirm::{
    read_stuck_ledger, save_mail_stuck_ledger, StuckLedger, StuckReminderEntry,
};
use codinghub_mail::steps::identity::read_watchdog_anomaly;
use codinghub_mail::steps::lock::{
    acquire_deliver_lock, deliver_lock_fresh, read_deliver_lock, release_deliver_lock,
    AcquireDeliverOpts,
};
use codinghub_project::roster::{is_member_paused, RosterMember};
use codinghub_project::rotate_overlimit::{
    read_rotate_overlimit_state, update_rotate_overlimit_state,
};
use codinghub_rpc_types::subcli::SubcliJobMeta;
use codinghub_rpc_types::RotateOverlimitSeat;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn test_env(home: &Path) -> HashMap<String, String> {
    HashMap::from([
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("HOME".to_string(), home.to_string_lossy().into_owned()),
    ])
}

#[test]
fn watchdog_md_lifecycle_writer_mail_reader_roundtrip() {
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
    ];
    for (patch, expected) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let env = test_env(&root.join("home"));
        let ledger_path = root.join("work/status/watchdog.md");
        let mut ledger = WatchdogLedger::default();
        {
            let slot = member_state_mut(&mut ledger.machine, "supervisor");
            let obj = slot.as_object_mut().expect("slot object");
            for (k, v) in &patch {
                obj.insert(k.clone(), v.clone());
            }
        }
        save_ledger(&ledger, &ledger_path, Some(&env)).expect("save_ledger");
        // The real on-disk shape is lifecycle's machine block.
        let on_disk = std::fs::read_to_string(&ledger_path).expect("ledger on disk");
        assert!(on_disk.contains("<!-- machine\n"), "real machine block header");
        assert!(on_disk.contains("\n-->\n"), "real machine block footer");

        assert_eq!(read_watchdog_anomaly(&root, "supervisor"), Some(expected));
        let loaded = load_ledger(&ledger_path);
        assert_eq!(loaded.machine["members"]["supervisor"]["st"], patch["st"]);
    }
}

#[test]
fn rotate_lock_writer_reader_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let patch = json!({
        "pid": 424242,
        "phase": "preparing",
        "blocked": true,
        "reason": "测试往返",
        "startTime": "11111"
    });
    let written = write_rotate_lock(&root, "supervisor", &patch).expect("write_rotate_lock");
    assert_eq!(written["phase"], json!("preparing"));

    let read = read_rotate_lock(&root, "supervisor").expect("read_rotate_lock");
    assert_eq!(read["pid"], json!(424242));
    assert_eq!(read["phase"], json!("preparing"));
    assert_eq!(read["blocked"], json!(true));
    assert_eq!(read["startTime"], json!("11111"));
    // The watchdog wrapper and the strict reader see the same file.
    assert_eq!(watchdog_read_rotate_lock(&root, "supervisor"), Some(read.clone()));
    assert_eq!(
        strict_read_rotate_lock(&root, "supervisor").expect("strict read"),
        read
    );

    // Merge semantics: a second patch merges instead of replacing.
    let merged = write_rotate_lock(&root, "supervisor", &json!({"phase": "switching"}))
        .expect("merge write");
    assert_eq!(merged["pid"], json!(424242));
    assert_eq!(merged["phase"], json!("switching"));
    assert_eq!(
        read_rotate_lock(&root, "supervisor").expect("re-read")["phase"],
        json!("switching")
    );

    assert!(delete_rotate_lock(&root, "supervisor"));
    assert_eq!(read_rotate_lock(&root, "supervisor"), None);
}

#[test]
fn seat_hold_file_existence_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let member = RosterMember {
        role: "supervisor".into(),
        ..Default::default()
    };
    assert!(!is_member_paused(Some(&root), &member));
    // The `.hold` file has no in-tree writer: it is an existence-only
    // external flag (human/tool touches it). Creating/removing the
    // empty file is the true writer contract.
    let hold = root.join("work/status/supervisor.hold");
    std::fs::create_dir_all(hold.parent().expect("parent")).expect("mkdir");
    std::fs::write(&hold, "").expect("touch hold");
    assert!(is_member_paused(Some(&root), &member));
    std::fs::remove_file(&hold).expect("remove hold");
    assert!(!is_member_paused(Some(&root), &member));

    let runtime_hold = root.join("work/runtime/supervisor.hold");
    std::fs::create_dir_all(runtime_hold.parent().expect("parent")).expect("mkdir");
    std::fs::write(&runtime_hold, "").expect("touch runtime hold");
    assert!(is_member_paused(Some(&root), &member));
}

#[test]
fn mail_stuck_ledger_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let ledger = StuckLedger {
        v: 1,
        reminders: vec![StuckReminderEntry {
            key: "supervisor:1700000000000-000001-leader".into(),
            event: "escalated".into(),
            role: "supervisor".into(),
            reason: "busy".into(),
            ids: vec!["1700000000000-000001-leader".into()],
            at: 1_700_000_100_000,
            via: "courier".into(),
            term: Some("t-sup".into()),
            osc: Some(true),
            last_osc_at: Some(1_700_000_100_500),
            osc_reason: None,
        }],
    };
    assert!(save_mail_stuck_ledger(&root, &ledger));
    let read = read_stuck_ledger(&root);
    assert_eq!(read.v, 1);
    assert_eq!(read.reminders.len(), 1);
    let entry = &read.reminders[0];
    assert_eq!(entry.event, "escalated");
    assert_eq!(entry.at, 1_700_000_100_000);
    assert_eq!(entry.ids, vec!["1700000000000-000001-leader".to_string()]);
    assert_eq!(entry.role, "supervisor");

    // Core's pane builder parses the same file shape directly
    // (`reminders[].event/at/ids`); verify those fields exist as such.
    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("work/status/mail-stuck.json")).expect("stuck file"),
    )
    .expect("stuck json");
    let arr = raw["reminders"].as_array().expect("reminders array");
    assert_eq!(arr[0]["event"], json!("escalated"));
    assert_eq!(arr[0]["at"], json!(1_700_000_100_000_i64));
    assert_eq!(arr[0]["ids"][0], json!("1700000000000-000001-leader"));
}

#[test]
fn mail_letter_enqueue_transition_cross_read_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("ledger")).expect("ledger dir");
    std::fs::write(
        root.join("ledger/roster.md"),
        "# 名册\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t0 |  |  |  | local | active |  |\n| supervisor | supervisor | claude | t1 |  |  |  | local | active |  |\n",
    )
    .expect("roster");

    // Lifecycle adapter writes; mail reads.
    let (id, deduped) = enqueue_mail_record(
        &root,
        &EnqueueMailReq {
            from: "leader".into(),
            to: "supervisor".into(),
            mail_type: Some("task".into()),
            signed: "[from: leader] roundtrip hello".into(),
            now_ms: 1_700_000_000_000,
            ..Default::default()
        },
    )
    .expect("enqueue_mail_record");
    assert!(!deduped);
    let rec = read_mail(&root, "supervisor", &id).expect("mail read_mail");
    assert_eq!(rec["from"], json!("leader"));
    assert_eq!(rec["id"], json!(id));
    assert!(
        read_mail_record(&root, "supervisor", &id).is_some(),
        "lifecycle read_mail_record sees the same letter"
    );

    // Lifecycle transition writes; mail reads the new state back.
    let patched = transition_mail_checked(
        &root,
        "supervisor",
        &id,
        &json!({"state": "read"}),
        None,
    )
    .expect("transition_mail_checked")
    .expect("letter exists");
    assert_eq!(patched["state"], json!("read"));
    let reread = read_mail(&root, "supervisor", &id).expect("mail re-read");
    assert_eq!(reread["state"], json!("read"));
}

#[test]
fn mail_log_append_read_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let id = "1700000000000-000001-leader";
    append_mail_log(
        &root,
        "supervisor",
        "delivered",
        LogFields {
            from: "leader",
            to: "supervisor",
            id,
            reason: "ok",
            extra: "",
            now: Some(1_700_000_000_000),
        },
        None,
    )
    .expect("append_mail_log");
    let entries = read_mail_log_entries(&root, "supervisor");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].event, "delivered");
    assert_eq!(entries[0].id, id);
    assert_eq!(entries[0].from, "leader");
}

#[test]
fn subcli_meta_write_read_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let job_dir: PathBuf = root.join("work/subcli/jobs/job-alpha");
    std::fs::create_dir_all(&job_dir).expect("job dir");
    let meta = SubcliJobMeta {
        job: "job-alpha".into(),
        status: "running".into(),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        cli: "claude".into(),
        title: "往返测试".into(),
        ..Default::default()
    };
    codinghub_subcli::jobs::write_job_meta(&job_dir, &meta).expect("write_job_meta");
    let read = codinghub_subcli::jobs::read_job_meta(&job_dir)
        .expect("read_job_meta")
        .expect("meta present");
    assert_eq!(read.job, "job-alpha");
    assert_eq!(read.status, "running");
    assert_eq!(read.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(read.cli, "claude");
    assert_eq!(read.title, "往返测试");

    let listed = codinghub_subcli::jobs::list_all_job_metas(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].meta.job, "job-alpha");
    assert_eq!(listed[0].job_dir, job_dir);
}

#[test]
fn rotate_settings_write_read_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("home/.config/codinghub/rotate-settings.json");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let written = write_rotate_settings(
        &path,
        &json!({"warnEnabled": true, "agyDbMb": 2048, "prepareTimeoutMin": 10}),
    )
    .expect("write_rotate_settings");
    assert!(written.warn_enabled);
    assert_eq!(written.agy_db_mb, 2048);
    assert_eq!(written.prepare_timeout_min, 10);

    let read = read_rotate_settings(&path);
    assert!(read.warn_enabled);
    assert_eq!(read.agy_db_mb, 2048);
    assert_eq!(read.prepare_timeout_min, 10);

    // Out-of-range numbers clamp the same way on write and read.
    let clamped = write_rotate_settings(&path, &json!({"agyDbMb": 999_999}))
        .expect("clamping write");
    assert_eq!(clamped.agy_db_mb, 4096);
    assert_eq!(read_rotate_settings(&path).agy_db_mb, 4096);
}

fn fake_stat(pid: i64, starttime: &str) -> String {
    let mut fields: Vec<&str> = vec!["S"];
    fields.extend(vec!["0"; 18]);
    fields.push(starttime);
    format!("{pid} (fake) {}", fields.join(" "))
}

#[test]
fn revive_owner_roundtrip_with_token_and_start_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let proc_root = root.join("proc");
    let pdir = proc_root.join("424242");
    std::fs::create_dir_all(&pdir).expect("mkdir fake proc");
    std::fs::write(pdir.join("stat"), fake_stat(424242, "11111")).expect("stat");

    let mut lock = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        5000,
        424242,
        &proc_root,
    );
    assert!(lock.acquired);
    let owner = lock.owner().expect("owner()");
    assert_eq!(owner.pid, 424242);
    assert_eq!(owner.ts, 5000);

    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(
            root.join("work/runtime/.revive-leader.lock/owner.json"),
        )
        .expect("owner.json"),
    )
    .expect("owner json");
    assert_eq!(raw["pid"], json!(424242));
    assert_eq!(raw["startTime"], json!("11111"));
    let token = raw["token"].as_str().expect("token stamped").to_string();
    assert!(!token.is_empty());

    lock.renew();
    let renewed: Value = serde_json::from_str(
        &std::fs::read_to_string(
            root.join("work/runtime/.revive-leader.lock/owner.json"),
        )
        .expect("owner after renew"),
    )
    .expect("renewed json");
    assert_eq!(renewed["token"], json!(token), "renew keeps the same token");

    lock.release();
    assert!(!root.join("work/runtime/.revive-leader.lock").exists());
}

#[test]
fn deliver_lock_acquire_read_release_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let now = 1_700_000_000_000_i64;
    let acquired = acquire_deliver_lock(&root, "supervisor", now, 4242, &AcquireDeliverOpts::default());
    assert!(acquired.ok, "acquire deliver lock: {acquired:?}");
    let token = acquired.token.clone().expect("deliver token");
    assert!(!token.is_empty());

    let rec = read_deliver_lock(&root, "supervisor").expect("read_deliver_lock");
    assert_eq!(rec.pid, 4242);
    assert_eq!(rec.at, now);
    assert_eq!(rec.token.as_deref(), Some(token.as_str()));
    assert!(deliver_lock_fresh(&rec, now));

    // Wrong token: release refused, lock file survives.
    let wrong = release_deliver_lock(&root, "supervisor", 4242, Some("not-the-token"), 2_000);
    assert!(!wrong.released, "wrong token must not release: {wrong:?}");
    assert!(read_deliver_lock(&root, "supervisor").is_some());

    let released = release_deliver_lock(&root, "supervisor", 4242, Some(&token), 2_000);
    assert!(released.released, "right token releases: {released:?}");
    assert!(read_deliver_lock(&root, "supervisor").is_none());
}

#[test]
fn rotate_overlimit_state_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let seat = RotateOverlimitSeat {
        role: "supervisor".into(),
        tier: "require".into(),
        hold_active: true,
        bound_native_id: Some(Some("native-1".into())),
        require_letter_id: Some(Some("letter-1".into())),
        ..Default::default()
    };
    let written = update_rotate_overlimit_state(root.as_path(), |state| {
        state
            .seats
            .insert("supervisor".to_string(), seat.clone());
    });
    assert_eq!(written.seats.len(), 1);

    let read = read_rotate_overlimit_state(&root);
    let got = read.seats.get("supervisor").expect("seat persisted");
    assert_eq!(got.role, "supervisor");
    assert_eq!(got.tier, "require");
    assert!(got.hold_active);
    assert_eq!(got.bound_native_id, Some(Some("native-1".to_string())));
    assert_eq!(got.require_letter_id, Some(Some("letter-1".to_string())));
}
