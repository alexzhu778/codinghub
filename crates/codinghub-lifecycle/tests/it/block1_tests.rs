//! Stage 185 M2 block-1 integration tests: schedules engine matrix,
//! persistence guards, delivery semantics, rotate_config, system
//! prompts and the loop-switch defaults. Everything writes only into
//! `tempfile` isolation dirs.

use codinghub_lifecycle::schedules::{
    compute_next_run_at_value, delete_schedule, format_schedule_mail_body_value,
    list_schedules, run_schedule_now, tick_project_schedules, toggle_schedule,
    upsert_schedule, ScheduleDelivery, ScheduleDeliveryResult,
    ToggleOptions, UpsertOptions, schedules_file_path,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;
use codinghub_rpc_types::caller::VerifiedCaller;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};

struct StubTerminalIo;

impl TerminalIo for StubTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen".to_string()))
    }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> {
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
}

struct StubMailSender;

impl MailSender for StubMailSender {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "mail-test".to_string(),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

#[cfg(unix)]
struct StubSeatStateSource;

impl codinghub_lifecycle::SeatStateSource for StubSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &std::path::Path,
    ) -> Result<Vec<serde_json::Value>, codinghub_rpc_types::CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(
        &self,
        _project_root: &std::path::Path,
        _role: &str,
    ) -> Result<Option<serde_json::Value>, codinghub_rpc_types::CoreRpcError> {
        Ok(None)
    }
}

fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}
#[cfg(not(unix))]
fn mode_of(_path: &Path) -> u32 {
    0o666
}

fn ok_deliver(log: &Arc<Mutex<Vec<String>>>) -> impl Fn(&ScheduleDelivery) -> Result<ScheduleDeliveryResult, MailSendError> + Send + Sync + 'static {
    let log = log.clone();
    move |d: &ScheduleDelivery| {
        log.lock().expect("log").push(d.signed.clone());
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-1".to_string()),
        })
    }
}

fn task_input(overrides: Value) -> Value {
    let mut base = json!({
        "name": "每日简报",
        "to": "leader",
        "message": "请处理今日简报",
        "trigger": {"kind": "daily", "hour": 9, "minute": 30}
    });
    if let (Value::Object(base_obj), Value::Object(over)) = (&mut base, overrides) {
        for (k, v) in over {
            base_obj.insert(k, v);
        }
    }
    base
}

fn now_jan15_10am() -> i64 {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
        .single()
        .expect("dt")
        .timestamp_millis()
}

fn read_disk_tasks(root: &Path) -> Vec<Value> {
    let raw = std::fs::read_to_string(schedules_file_path(root)).expect("read store");
    let parsed: Value = serde_json::from_str(&raw).expect("store json");
    parsed["tasks"].as_array().expect("tasks array").clone()
}

#[test]
fn upsert_new_daily_persists_0600_and_lists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let outcome = upsert_schedule(
        root,
        &task_input(json!({})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("upsert");
    let task = &outcome.task;
    assert!(task["id"].as_str().expect("id").starts_with("sch-"));
    assert_eq!(task["enabled"], json!(true), "absent enabled defaults true (JS)");
    assert_eq!(task["runCount"], json!(0));
    assert_eq!(task["lastStatus"], Value::Null);
    // next run: tomorrow 09:30 local (now is 10:00)
    let next = task["nextRunAt"].as_str().expect("nextRunAt");
    let recomputed = compute_next_run_at_value(&task["trigger"], now).expect("recompute");
    assert_eq!(next, recomputed);
    let file = schedules_file_path(root);
    assert_eq!(mode_of(&file), 0o600);
    let listed = list_schedules(root);
    assert_eq!(listed.tasks.len(), 1);
    assert_eq!(listed.project_root, root.to_path_buf());
}

#[test]
fn trigger_matrix_all_kinds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am(); // local Thu 2026-01-15 10:00
    let cases: Vec<Value> = vec![
        json!({"kind":"once_at","runAt":"2026-01-20T08:00:00"}),
        json!({"kind":"once_delay","delayMinutes":90}),
        json!({"kind":"once_delay","hours":2,"minutes":15}),
        json!({"kind":"daily","hour":8,"minute":0}),
        json!({"kind":"daily","hour":18,"minute":45}),
        json!({"kind":"weekly","weekdays":[5,1,5],"hour":9,"minute":0}),
        json!({"kind":"monthly","dayOfMonth":31,"hour":9,"minute":0}),
        json!({"kind":"monthly","dayOfMonth":5,"hour":9,"minute":0}),
    ];
    for (i, trigger) in cases.iter().enumerate() {
        let input = task_input(json!({"name": format!("t{i}"), "trigger": trigger}));
        let outcome = upsert_schedule(
            root,
            &input,
            UpsertOptions {
                allowed_recipients: None,
                now_ms: now,
            },
        )
        .unwrap_or_else(|e| panic!("case {i} {trigger}: {e}"));
        let task = &outcome.task;
        let next = task["nextRunAt"].as_str().unwrap_or_else(|| panic!("case {i} needs nextRunAt"));
        // nextRunAt must be in the future and match compute (once_delay
        // manual check: now + delay)
        let next_ms = codinghub_lifecycle::schedules::parse_local_or_iso_date(next).expect("parse next");
        assert!(next_ms > now, "case {i} next in future");
        if trigger["kind"] == "once_delay" {
            let delay = task["trigger"]["delayMinutes"].as_i64().expect("delayMinutes");
            assert_eq!(next_ms, now + delay * 60_000, "case {i}");
            assert_eq!(compute_next_run_at_value(&task["trigger"], now), None, "once_delay compute is null");
        } else {
            assert_eq!(
                Some(next.to_string()),
                compute_next_run_at_value(&task["trigger"], now),
                "case {i}"
            );
        }
    }
    // weekly dedup normalized in storage
    let tasks = read_disk_tasks(root);
    let weekly = tasks.iter().find(|t| t["trigger"]["kind"] == "weekly").expect("weekly task");
    assert_eq!(weekly["trigger"]["weekdays"], json!([1, 5]));
    // once_delay normalized from hours/minutes
    let delay_task = tasks
        .iter()
        .find(|t| t["trigger"]["kind"] == "once_delay" && t["name"] == "t2")
        .expect("delay task");
    assert_eq!(delay_task["trigger"]["delayMinutes"], json!(135));
    assert_eq!(delay_task["trigger"].get("hours"), None);
}

#[test]
fn validation_rejects_bad_name_recipient_message_trigger_and_past_once_at() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let allowed = vec!["leader".to_string(), "supervisor".to_string()];
    let opts = UpsertOptions {
        allowed_recipients: Some(&allowed),
        now_ms: now,
    };
    let bad_cases: Vec<(Value, &str)> = vec![
        (task_input(json!({"name": "   "})), "name 去首尾空白后长度必须为 1..80"),
        (task_input(json!({"name": "x".repeat(81)})), "name 去首尾空白后长度必须为 1..80"),
        (task_input(json!({"name": 42})), "name 必须是非空字符串"),
        (task_input(json!({"to": "human"})), "收件人不能是 human"),
        (task_input(json!({"to": "ghost"})), "收件人不在允许列表内：ghost"),
        (task_input(json!({"to": "  "})), "to 必须是非空字符串"),
        (task_input(json!({"message": ""})), "message 去首尾空白后长度必须为 1..4000"),
        (task_input(json!({"message": "y".repeat(4001)})), "message 去首尾空白后长度必须为 1..4000"),
        (task_input(json!({"enabled": "yes"})), "enabled 必须是布尔值"),
        (task_input(json!({"trigger": {"kind": "yearly"}})), "trigger.kind 必须是以下之一"),
        (task_input(json!({"trigger": {"kind": "once_at", "runAt": "2026-01-01T00:00:00Z"}})), "单次定时时间必须在未来"),
        (task_input(json!({"trigger": {"kind": "once_at", "runAt": "2026-02-31T00:00:00"}})), "非法的时间格式"),
        (task_input(json!({"trigger": {"kind": "once_delay", "delayMinutes": 0}})), "once_delay.delayMinutes"),
        (task_input(json!({"trigger": {"kind": "weekly", "weekdays": [7], "hour": 1, "minute": 0}})), "weekly.weekdays 每项必须是 0..6"),
        (task_input(json!({"trigger": {"kind": "monthly", "dayOfMonth": 32, "hour": 1, "minute": 0}})), "monthly.dayOfMonth 必须是 1..31"),
    ];
    for (input, needle) in bad_cases {
        let err = upsert_schedule(root, &input, opts).expect_err("must reject");
        assert_eq!(err.code, "INVALID_PARAMS", "{needle}: {err}");
        assert_eq!(err.exit_code, 2);
        assert!(err.message.contains(needle), "case {needle}: got {}", err.message);
    }
    // non-object input
    let err = upsert_schedule(root, &json!(42), opts).expect_err("non-object");
    assert!(err.message.contains("task 必须是对象"), "{err}");
    // nothing was written
    assert!(list_schedules(root).tasks.is_empty());
}

#[test]
fn upsert_update_preserves_runtime_fields_and_unknown_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let created = upsert_schedule(
        root,
        &task_input(json!({"customField": {"keep": 1}})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("create");
    let id = created.task["id"].as_str().expect("id").to_string();
    // Simulate a run: runCount=3, lastStatus=ok persisted on disk.
    let mut tasks = read_disk_tasks(root);
    tasks[0]["customField"] = json!({"keep": 1});
    tasks[0]["runCount"] = json!(3);
    tasks[0]["lastStatus"] = json!("ok");
    tasks[0]["lastMailId"] = json!("mail-9");
    let file = schedules_file_path(root);
    std::fs::write(&file, format!("{}\n", serde_json::json!({"version":1,"tasks":tasks}))).expect("seed");
    // Update with same trigger fields but new name/message: nextRunAt preserved.
    let before_next = tasks[0]["nextRunAt"].clone();
    let updated = upsert_schedule(
        root,
        &task_input(json!({"id": id, "name": "renamed", "message": "new body"})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now + 60_000,
        },
    )
    .expect("update");
    assert_eq!(updated.task["name"], json!("renamed"));
    assert_eq!(updated.task["runCount"], json!(3));
    assert_eq!(updated.task["lastStatus"], json!("ok"));
    assert_eq!(updated.task["lastMailId"], json!("mail-9"));
    assert_eq!(updated.task["nextRunAt"], before_next, "unchanged trigger keeps nextRunAt");
    assert_eq!(updated.task["customField"], json!({"keep": 1}), "unknown fields preserved");
    assert_eq!(updated.task["createdAt"], created.task["createdAt"]);
    // Updating a missing id -> NOT_FOUND exit 1
    let err = upsert_schedule(
        root,
        &task_input(json!({"id": "sch-nope"})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect_err("missing id");
    assert_eq!(err.code, "NOT_FOUND");
    assert_eq!(err.exit_code, 1);
}

#[test]
fn toggle_semantics_and_roster_reject() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let created = upsert_schedule(
        root,
        &task_input(json!({"trigger": {"kind": "once_at", "runAt": "2026-01-10T08:00:00Z"}, "enabled": false})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("create disabled past once_at");
    let id = created.task["id"].as_str().expect("id").to_string();
    assert_eq!(created.task["nextRunAt"], Value::Null);
    // Enabling a past once_at -> invalid
    let err = toggle_schedule(
        root,
        &id,
        true,
        ToggleOptions {
            now_ms: now,
            allowed_recipients: None,
        },
    )
    .expect_err("past once_at enable");
    assert!(err.message.contains("单次定时时间已过去"), "{err}");
    // Daily task: disable clears nextRunAt; enable recomputes
    let daily = upsert_schedule(
        root,
        &task_input(json!({})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("daily");
    let daily_id = daily.task["id"].as_str().expect("id").to_string();
    let off = toggle_schedule(
        root,
        &daily_id,
        false,
        ToggleOptions {
            now_ms: now,
            allowed_recipients: None,
        },
    )
    .expect("disable");
    assert_eq!(off.task["enabled"], json!(false));
    assert_eq!(off.task["nextRunAt"], Value::Null);
    let on = toggle_schedule(
        root,
        &daily_id,
        true,
        ToggleOptions {
            now_ms: now,
            allowed_recipients: None,
        },
    )
    .expect("enable");
    assert_eq!(on.task["enabled"], json!(true));
    assert!(on.task["nextRunAt"].as_str().is_some());
    // Roster reject: recipient removed from allow-list -> enable refused
    let err2 = toggle_schedule(
        root,
        &daily_id,
        true,
        ToggleOptions {
            now_ms: now,
            allowed_recipients: Some(&["supervisor".to_string()]),
        },
    )
    .expect_err("roster reject");
    assert!(err2.message.contains("收件人不在允许列表内"), "{err2}");
    // Missing task -> NOT_FOUND
    let err3 = toggle_schedule(
        root,
        "sch-missing",
        true,
        ToggleOptions {
            now_ms: now,
            allowed_recipients: None,
        },
    )
    .expect_err("missing");
    assert_eq!(err3.code, "NOT_FOUND");
    // Empty id -> INVALID_PARAMS
    let err4 = toggle_schedule(
        root,
        "  ",
        true,
        ToggleOptions {
            now_ms: now,
            allowed_recipients: None,
        },
    )
    .expect_err("empty id");
    assert_eq!(err4.code, "INVALID_PARAMS");
}

#[test]
fn delete_schedule_and_not_found() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let created = upsert_schedule(
        root,
        &task_input(json!({})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("create");
    let id = created.task["id"].as_str().expect("id").to_string();
    let deleted = delete_schedule(root, &id).expect("delete");
    assert!(deleted.deleted);
    assert_eq!(deleted.id, id);
    assert!(deleted.tasks.is_empty());
    let err = delete_schedule(root, &id).expect_err("double delete");
    assert_eq!(err.code, "NOT_FOUND");
    let err2 = delete_schedule(root, "").expect_err("empty id");
    assert_eq!(err2.code, "INVALID_PARAMS");
    // numeric id normalization (JS normalizeId accepts finite numbers)
    let err3 = delete_schedule(root, "42").expect_err("numeric string id missing");
    assert_eq!(err3.code, "NOT_FOUND");
}

#[test]
fn run_now_delivers_signed_body_without_changing_enabled_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let created = upsert_schedule(
        root,
        &task_input(json!({})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("create");
    let id = created.task["id"].as_str().expect("id").to_string();
    let log = Arc::new(Mutex::new(Vec::new()));
    let deliver = ok_deliver(&log);
    let outcome = run_schedule_now(root, &id, &deliver, now + 5_000).expect("run now");
    assert!(outcome.ok);
    assert_eq!(outcome.mail_id.as_deref(), Some("mail-1"));
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.task["runCount"], json!(1));
    assert_eq!(outcome.task["lastStatus"], json!("ok"));
    assert_eq!(outcome.task["enabled"], json!(true), "runNow must not change enabled");
    assert_eq!(outcome.task["nextRunAt"], created.task["nextRunAt"], "runNow must not recompute nextRunAt");
    let bodies = log.lock().expect("log");
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0],
        format!("[from: scheduler] [SCHEDULE {id} · 每日简报] 请处理今日简报")
    );
    assert_eq!(
        format_schedule_mail_body_value(&created.task),
        bodies[0]
    );
    drop(bodies); // release the log mutex before the missing-id run below
    // Missing id -> NOT_FOUND before any delivery
    let err = run_schedule_now(root, "sch-missing", &deliver, now).expect_err("missing");
    assert_eq!(err.code, "NOT_FOUND");
    assert_eq!(log.lock().expect("log").len(), 1);
}

#[test]
fn run_now_recipient_not_in_roster_persists_error_and_disables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let now = now_jan15_10am();
    let created = upsert_schedule(
        root,
        &task_input(json!({})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("create");
    let id = created.task["id"].as_str().expect("id").to_string();
    let deliver = |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        Err(MailSendError::RecipientNotInRoster(
            "收件人已不在席位表（roster.md）中：leader".to_string(),
        ))
    };
    let outcome = run_schedule_now(root, &id, &deliver, now).expect("run now records error");
    assert!(!outcome.ok);
    assert_eq!(outcome.mail_id, None);
    assert_eq!(
        outcome.error.as_deref(),
        Some("收件人已不在席位表（roster.md）中：leader")
    );
    // Persisted to disk: disabled, nextRunAt null, lastError saved.
    let tasks = read_disk_tasks(root);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["enabled"], json!(false));
    assert_eq!(tasks[0]["nextRunAt"], Value::Null);
    assert_eq!(tasks[0]["lastStatus"], json!("error"));
    assert_eq!(tasks[0]["runCount"], json!(1));
    assert_eq!(
        tasks[0]["lastError"],
        json!("收件人已不在席位表（roster.md）中：leader")
    );
    // Transient errors do NOT disable and preserve lastMailId.
    let created2 = upsert_schedule(
        root,
        &task_input(json!({"name": "second"})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: now,
        },
    )
    .expect("create2");
    let id2 = created2.task["id"].as_str().expect("id").to_string();
    let fail = |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        Err(MailSendError::Transient("smtp busy".to_string()))
    };
    let outcome2 = run_schedule_now(root, &id2, &fail, now).expect("transient recorded");
    assert!(!outcome2.ok);
    let tasks2 = read_disk_tasks(root);
    let second = tasks2.iter().find(|t| t["id"] == id2).expect("second task");
    assert_eq!(second["enabled"], json!(true), "transient must not disable");
    assert!(second["nextRunAt"].as_str().is_some());
    assert_eq!(second["lastError"], json!("smtp busy"));
}

#[test]
fn tick_fires_due_once_after_long_downtime_and_completes_one_shot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let t0 = now_jan15_10am();
    // daily due at 09:30 today (already past at t0=10:00)
    let daily = upsert_schedule(
        root,
        &task_input(json!({"trigger": {"kind": "daily", "hour": 9, "minute": 30}})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 86_400_000,
        },
    )
    .expect("daily seeded yesterday");
    let daily_id = daily.task["id"].as_str().expect("id").to_string();
    // one-shot due in the past relative to tick time
    let once = upsert_schedule(
        root,
        &task_input(json!({
            "name": "once",
            "trigger": {"kind": "once_delay", "delayMinutes": 30}
        })),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 3_600_000,
        },
    )
    .expect("once");
    let once_id = once.task["id"].as_str().expect("id").to_string();
    // Simulate 3 days of downtime: tick at t0 + 3 days.
    let tick_now = t0 + 3 * 86_400_000;
    let log = Arc::new(Mutex::new(Vec::new()));
    let deliver = ok_deliver(&log);
    let outcome = tick_project_schedules(root, &deliver, tick_now);
    assert!(!outcome.skipped_busy);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(outcome.triggered.len(), 2, "each due task fires exactly once despite 3-day gap");
    assert_eq!(log.lock().expect("log").len(), 2);
    let tasks = read_disk_tasks(root);
    let daily_after = tasks.iter().find(|t| t["id"] == daily_id).expect("daily");
    assert_eq!(daily_after["runCount"], json!(1), "no catch-up replay");
    assert_eq!(daily_after["enabled"], json!(true));
    let daily_next_ms = codinghub_lifecycle::schedules::parse_local_or_iso_date(
        daily_after["nextRunAt"].as_str().expect("next"),
    )
    .expect("parse next");
    assert!(daily_next_ms > tick_now, "recurring rolls to future slot");
    let once_after = tasks.iter().find(|t| t["id"] == once_id).expect("once");
    assert_eq!(once_after["enabled"], json!(false));
    assert_eq!(once_after["nextRunAt"], Value::Null);
    assert!(once_after["completedAt"].as_str().is_some());
    // Second tick immediately: nothing due.
    let outcome2 = tick_project_schedules(root, &deliver, tick_now);
    assert!(outcome2.triggered.is_empty());
    assert_eq!(log.lock().expect("log").len(), 2);
}

#[test]
fn tick_skips_busy_reentrancy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = now_jan15_10am();
    let created = upsert_schedule(
        &root,
        &task_input(json!({"trigger": {"kind": "once_delay", "delayMinutes": 1}})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 120_000,
        },
    )
    .expect("create");
    let _id = created.task["id"].as_str().expect("id").to_string();
    let root_clone = root.clone();
    let deliver = |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-reentrant".to_string()),
        })
    };
    let outer = tick_project_schedules(&root_clone, &deliver, t0);
    assert_eq!(outer.triggered.len(), 1);
    // Direct simulated busy: a deliver function that itself calls tick.
    let root2 = root.clone();
    let slot: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
    let slot2 = slot.clone();
    let reentrant = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        let inner_deliver = |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
            Ok(ScheduleDeliveryResult::default())
        };
        let inner = tick_project_schedules(&root2, &inner_deliver, t0 + 10_000_000);
        *slot2.lock().expect("slot") = Some(inner.skipped_busy);
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-outer".to_string()),
        })
    };
    // Seed another due task.
    let created2 = upsert_schedule(
        &root,
        &task_input(json!({
            "name": "again",
            "trigger": {"kind": "once_delay", "delayMinutes": 1}
        })),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 120_000,
        },
    )
    .expect("create2");
    let _ = created2;
    let outcome = tick_project_schedules(&root, &reentrant, t0);
    assert_eq!(outcome.triggered.len(), 1);
    assert_eq!(*slot.lock().expect("slot"), Some(true), "reentrant tick must be skippedBusy");
}

#[test]
fn tick_recipient_gone_disables_and_later_tasks_still_fire() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let t0 = now_jan15_10am();
    let first = upsert_schedule(
        root,
        &task_input(json!({"name": "first", "trigger": {"kind": "once_delay", "delayMinutes": 1}})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 120_000,
        },
    )
    .expect("first");
    let second = upsert_schedule(
        root,
        &task_input(json!({"name": "second", "trigger": {"kind": "once_delay", "delayMinutes": 1}})),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 120_000,
        },
    )
    .expect("second");
    let first_id = first.task["id"].as_str().expect("id").to_string();
    let second_id = second.task["id"].as_str().expect("id").to_string();
    let deliver = |d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        let name = d.task["name"].as_str().unwrap_or_default();
        if name == "first" {
            Err(MailSendError::RecipientNotInRoster(
                "收件人已不在席位表（roster.md）中：leader".to_string(),
            ))
        } else {
            Ok(ScheduleDeliveryResult {
                mail_id: Some("mail-2".to_string()),
            })
        }
    };
    let outcome = tick_project_schedules(root, &deliver, t0);
    assert_eq!(outcome.triggered, vec![second_id.clone()]);
    assert_eq!(outcome.errors.len(), 1);
    assert_eq!(outcome.errors[0].id, first_id);
    assert_eq!(outcome.errors[0].task_id, first_id);
    assert!(outcome.errors[0].message.contains("不在席位表"));
    let tasks = read_disk_tasks(root);
    let first_after = tasks.iter().find(|t| t["id"] == first_id).expect("first");
    assert_eq!(first_after["enabled"], json!(false));
    assert_eq!(first_after["completedAt"], Value::Null, "disable-on-error does not stamp completedAt");
    let second_after = tasks.iter().find(|t| t["id"] == second_id).expect("second");
    assert!(second_after["completedAt"].as_str().is_some(), "one-shot completes on tick success");
}

#[test]
fn corrupt_store_reads_empty_and_write_guard_env() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(schedules_file_path(root).parent().expect("parent")).expect("mkdir");
    std::fs::write(schedules_file_path(root), "{broken json").expect("seed corrupt");
    assert!(list_schedules(root).tasks.is_empty());
    std::fs::write(schedules_file_path(root), json!({"version":1,"tasks":"nope"}).to_string()).expect("seed2");
    assert!(list_schedules(root).tasks.is_empty());
    std::fs::write(
        schedules_file_path(root),
        json!({"version":1,"tasks":[42, {"id":"x"}, null]}).to_string(),
    )
    .expect("seed3");
    let listed = list_schedules(root);
    assert_eq!(listed.tasks.len(), 1, "non-object tasks filtered (JS readStore)");
    assert_eq!(listed.tasks[0]["id"], json!("x"));

    // Unified test-mode predicate (honors CODINGHUB_TEST, NODE_TEST_CONTEXT, and isolated runtime).
    use std::collections::HashMap;
    let test_env: HashMap<String, String> = [("CODINGHUB_TEST".to_string(), "1".to_string())]
        .into_iter()
        .collect();
    assert!(codinghub_lifecycle::schedules::schedules_is_test_mode(Some(&test_env)));
    let node_only: HashMap<String, String> =
        [("NODE_TEST_CONTEXT".to_string(), "child".to_string())].into_iter().collect();
    assert!(codinghub_lifecycle::schedules::schedules_is_test_mode(Some(&node_only)));
    // Guard refuses a registered real project under CODINGHUB_TEST=1.
    let fake_root = dir.path().join("fake-real-proj");
    std::fs::create_dir_all(&fake_root).expect("mkdir fake");
    let registry = dir.path().join("projects.json");
    std::fs::write(
        &registry,
        json!({"projects":[{"dir": fake_root.to_string_lossy()}]}).to_string(),
    )
    .expect("registry");
    let mut guard_env = test_env.clone();
    guard_env.insert(
        "CODINGHUB_TEST_REAL_REGISTRY".to_string(),
        registry.to_string_lossy().to_string(),
    );
    let err = codinghub_lifecycle::schedules::assert_writable_root(
        &fake_root,
        "schedules.writeStore",
        Some(&guard_env),
    )
    .expect_err("guard must refuse registered project");
    assert_eq!(err.code, "TEST_GUARD_BLOCKED");
    assert!(err.message.contains("禁止写入真实已登记项目"), "{err}");
    // Unified test_guard honors NODE_TEST_CONTEXT and isolated runtime signals.
    let mut node_env = node_only.clone();
    node_env.insert(
        "CODINGHUB_TEST_REAL_REGISTRY".to_string(),
        registry.to_string_lossy().to_string(),
    );
    let err = codinghub_lifecycle::schedules::assert_writable_root(&fake_root, "op", Some(&node_env))
        .expect_err("unified schedules guard must refuse NODE_TEST_CONTEXT writes to real root");
    assert_eq!(err.code, "TEST_GUARD_BLOCKED");
}

#[test]
fn rpc_layer_verified_caller_and_subcli_gates() {
    use codinghub_lifecycle::LifecycleService;
    use codinghub_rpc_types::{
        ScheduleListParams, ScheduleToggleParams, ScheduleUpsertParams, ScheduleTask,
        ScheduleTrigger,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    // roster fixture: leader + supervisor, human present.
    std::fs::create_dir_all(root.join("ledger")).expect("mkdir ledger");
    std::fs::write(
        root.join("ledger").join("roster.md"),
        "## 成员\n\n| 名字 | 职位 |\n|---|---|\n| human | human |\n| leader | leader |\n| supervisor | supervisor |\n",
    )
    .expect("roster");
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(StubTerminalIo),
        Arc::new(StubMailSender),
        Arc::new(StubSeatStateSource),
    );
    let leader = VerifiedCaller {
        seat: Some("leader".to_string()),
        position: Some("leader".to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some("t1".to_string()),
        cwd: root.clone(),
        project_root: Some(root.clone()),
        is_external: false,
        source: "test".to_string(),
        pid: Some(1),
        lang: Some("zh".to_string()),
    };
    // Missing caller -> exit 4
    let err = service
        .schedule_list(None, &ScheduleListParams::default())
        .expect_err("missing caller");
    assert_eq!(err.code, "CALLER_UNVERIFIED");
    assert_eq!(err.exit_code, 4);
    // Subcli caller -> exit 2 SUBCLI_FORBIDDEN
    let subcli = VerifiedCaller {
        is_subcli: true,
        subcli_job: Some("subcli1-x".to_string()),
        ..leader.clone()
    };
    let err2 = service
        .schedule_list(Some(&subcli), &ScheduleListParams::default())
        .expect_err("subcli caller");
    assert_eq!(err2.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err2.exit_code, 2);
    // Upsert via RPC with roster validation: human + ghost rejected.
    let mk_task = |to: &str| ScheduleTask {
        name: "rpc-task".to_string(),
        to: to.to_string(),
        message: "hello".to_string(),
        trigger: ScheduleTrigger::Daily {
            hour: 9,
            minute: 0,
            extra: Default::default(),
        },
        enabled: true,
        ..Default::default()
    };
    for (to, needle) in [("human", "human"), ("ghost", "不在允许列表内")] {
        let err = service
            .schedule_upsert(
                Some(&leader),
                &ScheduleUpsertParams {
                    project_root: None,
                    task: Some(mk_task(to)),
                    extra: Default::default(),
                },
            )
            .expect_err("rpc roster reject");
        assert_eq!(err.code, "INVALID_PARAMS", "{to}: {err}");
        assert!(err.message.contains(needle), "{to}: {err}");
    }
    let created = service
        .schedule_upsert(
            Some(&leader),
            &ScheduleUpsertParams {
                project_root: None,
                task: Some(mk_task("supervisor")),
                extra: Default::default(),
            },
        )
        .expect("rpc upsert");
    let created_task = created.task.expect("task");
    assert!(!created_task.id.is_empty());
    // Toggle without enabled -> INVALID_PARAMS (validateScheduleToggle parity)
    let err3 = service
        .schedule_toggle(
            Some(&leader),
            &ScheduleToggleParams {
                project_root: None,
                id: Some(created_task.id.clone()),
                enabled: None,
                extra: Default::default(),
            },
        )
        .expect_err("missing enabled");
    assert!(err3.message.contains("enabled 必须是布尔值"), "{err3}");
    // dispatch_json roundtrip
    let listed = service
        .dispatch_json("schedule.list", Some(&leader), json!({}))
        .expect("dispatch list");
    assert_eq!(listed["tasks"].as_array().expect("tasks").len(), 1);
    let err4 = service
        .dispatch_json("schedule.bogus", Some(&leader), json!({}))
        .expect_err("unknown method");
    assert_eq!(err4.code, "UNKNOWN_METHOD");
}
