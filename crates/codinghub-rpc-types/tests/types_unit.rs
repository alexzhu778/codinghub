#![recursion_limit = "256"]

//! Synthetic lossless round-trip tests for `codinghub-rpc-types`.
//!
//! All samples here are invented fixtures (no real mail content). The core
//! assertion everywhere is strict `serde_json::Value` equality after a
//! deserialize -> serialize round trip through the strongly typed DTO.

use codinghub_rpc_types::{
    CORE_RPC_METHODS, CoreIdempotencyFile, CoreRpcError, HIGH_PRIV_WRITE_METHODS, LedgerCategory,
    LedgerReadParams, MailRecord, MailStashMeta, MailState, MailStuckLedger, MailType,
    ProjectsFile, RotateLock, RotateOverlimitFile, RotateSettings, RpcCaller, RpcRequest,
    RpcResponse, ScalarValue, ScheduleFile, ScheduleTrigger, SeatRuntimeFile, SeatState,
    SeatStateRecord, SignedValue, SubcliEnrichedJobMeta, SubcliKickoffFile, SubcliRole,
    TimestampValue, codes, exit_code_for_code, extensible_string_enum,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashSet;

/// Round-trips `orig` through `T` and asserts byte-for-byte Value equality.
fn roundtrip<T>(orig: &Value) -> T
where
    T: DeserializeOwned + Serialize,
{
    let typed: T = serde_json::from_value(orig.clone()).expect("synthetic sample must deserialize");
    let rt = serde_json::to_value(&typed).expect("typed value must serialize");
    assert_eq!(&rt, orig, "lossless round trip failed");
    typed
}

fn base_local_mail() -> Value {
    json!({
        "v": 1,
        "id": "C100-synthetic",
        "ts": 1700000000000i64,
        "from": "supervisor",
        "to": "leader",
        "sha256": "synthetic-sha",
        "signed": "[from: supervisor] synthetic local letter",
        "state": "delivered",
        "type": "reply",
        "system": false,
        "attempts": 1,
        "expiresAt": 1700000060000i64,
        "holdReason": null,
        "holdSince": null,
        "via": null,
        "deliveredAt": 1700000001000i64,
        "readAt": 1700000002000i64,
        "deadReason": null,
        "stashId": null,
        "targetTerm": null,
        "targetEngine": null,
        "deliveredTerm": null,
        "deliveredEngine": null,
        "escalatedAt": null,
        "attemptInFlight": null,
        "fallbackTrail": [
            {"channel": "codinghub", "ok": false, "reason": "synthetic failure"},
            {"channel": "demo-project", "ok": true, "reason": ""}
        ],
        "firstNotifiedAt": 1700000001000i64,
        "lastNotifyAttemptAt": 1700000001000i64,
        "notificationCount": 1,
        "notificationId": "synthetic-notif",
        "notifiedAt": 1700000001000i64,
        "notifiedEngine": "claude",
        "notifiedTerm": "t-synthetic",
        "notifiedVia": "codinghub",
        "futureUnknownField": {"nested": [1, 2, 3]}
    })
}

#[test]
fn method_table_has_69_unique_entries_including_ops_exec_c1400_and_c1459() {
    assert_eq!(CORE_RPC_METHODS.len(), 69);
    let unique: HashSet<&str> = CORE_RPC_METHODS.iter().copied().collect();
    assert_eq!(unique.len(), 69, "method table must not contain duplicates");
    for required in [
        "ops.exec",
        "core.health",
        "mail.state",
        "mail.systemNow",
        "mail.admin.requeue",
        "gate.reportHumanInput",
        "watchdog.start",
        "watchdog.stop",
        "seat.env",
        "rotate.search",
        "rotate.adopt",
        "subcli.cancel",
        "subcli.reap",
        "subcli.kickoff",
        "subcli.adopt",
        "subcli.worktree",
        "subcli.worktrees",
        "subcli.attachInfo",
        "subcli.gc",
    ] {
        assert!(
            CORE_RPC_METHODS.contains(&required),
            "missing method {required}"
        );
    }
    // High-privilege surface: writes only (mail.read included; mail.inbox,
    // rotate.search, subcli.attachInfo excluded per C1400).
    for priv_m in [
        "ops.exec",
        "mail.send",
        "mail.read",
        "mail.systemNow",
        "mail.admin.requeue",
        "schedule.upsert",
        "watchdog.start",
        "watchdog.stop",
        "seat.env",
        "subcli.cancel",
        "subcli.reap",
        "subcli.kickoff",
        "subcli.adopt",
        "subcli.worktree",
    ] {
        assert!(
            HIGH_PRIV_WRITE_METHODS.contains(&priv_m),
            "expected high-priv method {priv_m}"
        );
    }
    for read_only in [
        "core.health",
        "hc.list",
        "mail.inbox",
        "mail.state",
        "rotate.search",
        "subcli.attachInfo",
        "subcli.worktrees",
    ] {
        assert!(
            !HIGH_PRIV_WRITE_METHODS.contains(&read_only),
            "read-only method {read_only} must not be in HIGH_PRIV_WRITE_METHODS"
        );
    }
}

#[test]
fn error_code_table_covers_every_documented_code() {
    let expected: &[(&str, i32)] = &[
        ("NOT_FOUND", 1),
        ("INTERNAL_ERROR", 1),
        ("INVALID_PARAMS", 2),
        ("IDEMPOTENCY_CONFLICT", 2),
        ("UNKNOWN_METHOD", 2),
        ("METHOD_NOT_FOUND", 2),
        ("SUBCLI_FORBIDDEN", 2),
        ("DECISION_FORBIDDEN", 2),
        ("CORE_UNAVAILABLE", 3),
        ("PROJECT_NOT_FOUND", 3),
        ("ROLE_UNMAPPED", 3),
        ("METHOD_DISABLED", 3),
        ("PROTOCOL_UNSUPPORTED", 3),
        ("TOO_MANY_SUBSCRIBERS", 3),
        ("TEST_GUARD_BLOCKED", 3),
        ("E_CORE_SOCK_TEST_UNSET", 3),
        ("CALLER_UNVERIFIED", 4),
        ("NO_MATCH", 4),
        ("ROLE_FORBIDDEN", 4),
        ("FORBIDDEN_VERIFIER_SUBCLI", 4),
        ("DUPLICATE_LIVE_TERMINALS", 4),
        ("MAIL_DEAD", 4),
        ("MAIL_ENQUEUE_FAILED", 4),
        ("COORD_ALLOCATE_FAILED", 4),
        ("OPS_FAILED", 4),
        ("LOCK_CONFLICT", 5),
        ("ROTATE_STATE_MISMATCH", 5),
        ("QUOTA_EXHAUSTED", 6),
        ("KICKOFF_REQUIRED", 6),
        ("TIMEOUT", 124),
        ("BRIDGE_TIMEOUT", 124),
    ];
    assert_eq!(codes::ALL.len(), expected.len());
    for (code, exit) in expected {
        assert_eq!(exit_code_for_code(code), Some(*exit), "code {code}");
    }
    assert_eq!(exit_code_for_code("DEFINITELY_NOT_A_CODE"), None);

    let err = CoreRpcError::invalid_params("synthetic bad params");
    assert_eq!(err.code, "INVALID_PARAMS");
    assert_eq!(err.exit_code, 2);
    assert_eq!(err.to_string(), "[INVALID_PARAMS] synthetic bad params");
    let err = CoreRpcError::for_code(codes::KICKOFF_REQUIRED, "synthetic kickoff");
    assert_eq!(err.exit_code, 6);
    let err = CoreRpcError::for_code("SOMETHING_NEW", "synthetic future");
    assert_eq!(err.exit_code, 1, "unknown codes fall back to exit 1");

    let wire = json!({
        "code": "LOCK_CONFLICT",
        "message": "synthetic lock clash",
        "exitCode": 5
    });
    roundtrip::<CoreRpcError>(&wire);
}

#[test]
fn rpc_caller_accepts_all_terminal_id_spellings() {
    for (key, expected) in [
        ("hcTerminalId", "term-a"),
        ("hcTermId", "term-b"),
        ("hcTerm", "term-c"),
    ] {
        let caller: RpcCaller =
            serde_json::from_value(json!({"pid": 42, key: expected, "seat": "leader"}))
                .expect("caller must parse");
        assert_eq!(caller.pid, Some(42));
        assert_eq!(caller.hc_terminal_id.as_deref(), Some(expected));
        assert_eq!(caller.seat.as_deref(), Some("leader"));
    }
    let caller: RpcCaller = serde_json::from_value(json!({
        "env": {"CODINGHUB_TEST": "1"}
    }))
    .expect("caller with env must parse");
    let env = caller.env.expect("env present");
    assert_eq!(env.get("CODINGHUB_TEST").map(String::as_str), Some("1"));
}

#[test]
fn rpc_envelope_round_trips_with_unknown_fields() {
    let request = json!({
        "v": 1,
        "id": 7,
        "method": "mail.inbox",
        "caller": {"pid": 99, "seat": "supervisor", "futureCallerField": true},
        "idempotencyKey": "synthetic-key",
        "timeoutMs": 5000,
        "params": {"projectRoot": "/synthetic/project", "futureParam": [1, 2]},
        "futureEnvelopeField": "keep-me"
    });
    let typed = roundtrip::<RpcRequest>(&request);
    assert_eq!(typed.method, "mail.inbox");
    assert_eq!(typed.id, json!(7));
    assert!(typed.extra.contains_key("futureEnvelopeField"));

    let response = json!({
        "v": 1,
        "id": 7,
        "ok": true,
        "result": {"letters": []},
        "replayed": false,
        "futureResponseField": 3
    });
    let typed = roundtrip::<RpcResponse>(&response);
    assert!(typed.ok);
    assert_eq!(typed.replayed, Some(false));
}

#[test]
fn local_standard_mail_round_trips_losslessly() {
    let orig = base_local_mail();
    let rec = roundtrip::<MailRecord>(&orig);
    assert_eq!(rec.id, "C100-synthetic");
    assert_eq!(rec.state, MailState::Delivered);
    assert_eq!(rec.type_field, Some(Some(MailType::Reply)));
    assert_eq!(
        rec.signed,
        SignedValue::Text("[from: supervisor] synthetic local letter".to_string())
    );
    assert_eq!(
        rec.delivered_at,
        Some(Some(TimestampValue::Millis(1700000001000)))
    );
    assert_eq!(
        rec.read_at,
        Some(Some(TimestampValue::Millis(1700000002000)))
    );
    // Explicit nulls stay explicit.
    assert_eq!(rec.dead_reason, Some(None));
    assert_eq!(rec.hold_reason, Some(None));
    assert_eq!(rec.attempt_in_flight, Some(None));
    assert_eq!(rec.system, Some(false));
    assert_eq!(rec.attempts, Some(1));
    let trail = rec.fallback_trail.expect("trail present");
    assert_eq!(trail.len(), 2);
    assert_eq!(trail[0].channel, "codinghub");
    assert!(!trail[0].ok);
    assert!(rec.extra.contains_key("futureUnknownField"));
}

#[test]
fn external_dispatch_mail_round_trips_losslessly() {
    let orig = json!({
        "v": 1,
        "id": "dispatch-synthetic",
        "ts": 1700000000000i64,
        "from": "ext-supervisor",
        "to": "leader",
        "sha256": "synthetic-sha",
        "signed": false,
        "state": "delivered",
        "type": null,
        "kind": "dispatch",
        "seq": 42,
        "mail_id": "dispatch-synthetic",
        "msg_id": "msg-synthetic",
        "task_id": "task-synthetic",
        "artifact_path": "/synthetic/artifact",
        "patches_dir": "/synthetic/patches",
        "created_at": "2024-01-01T00:00:00.000Z",
        "summary": "synthetic summary",
        "body": "synthetic body",
        "deliveredAt": "2024-01-01T00:00:01.000Z",
        "readAt": "2024-01-01T00:00:02.000Z"
    });
    let rec = roundtrip::<MailRecord>(&orig);
    assert_eq!(rec.signed, SignedValue::Bool(false));
    assert_eq!(rec.signed.as_bool(), Some(false));
    assert_eq!(
        rec.delivered_at,
        Some(Some(TimestampValue::Iso(
            "2024-01-01T00:00:01.000Z".to_string()
        )))
    );
    assert_eq!(
        rec.delivered_at
            .as_ref()
            .and_then(|o| o.as_ref())
            .and_then(TimestampValue::as_iso),
        Some("2024-01-01T00:00:01.000Z")
    );
    // Explicit null type stays explicit; absent system stays absent.
    assert_eq!(rec.type_field, Some(None));
    assert_eq!(rec.system, None);
    assert_eq!(
        rec.created_at,
        Some(Some("2024-01-01T00:00:00.000Z".to_string()))
    );
    assert_eq!(rec.seq, Some(Some(42)));
}

#[test]
fn mail_missing_keys_differ_from_explicit_nulls() {
    let minimal = json!({
        "v": 1,
        "id": "minimal-synthetic",
        "ts": 1700000000000i64,
        "from": "watchdog",
        "to": "leader",
        "sha256": "synthetic-sha",
        "signed": false,
        "state": "queued"
    });
    let rec = roundtrip::<MailRecord>(&minimal);
    assert_eq!(rec.type_field, None);
    assert_eq!(rec.delivered_at, None);
    assert_eq!(rec.read_at, None);
    assert_eq!(rec.dead_reason, None);
    assert_eq!(rec.attempts, None);
    let serialized = serde_json::to_value(&rec).expect("serialize");
    let obj = serialized.as_object().expect("object");
    assert!(
        !obj.contains_key("type"),
        "absent type must not be invented"
    );
    assert!(
        !obj.contains_key("deliveredAt"),
        "absent deliveredAt must not be invented as null"
    );

    // Same record with explicit nulls must keep the keys.
    let mut with_nulls = minimal.clone();
    let map = with_nulls.as_object_mut().expect("object");
    map.insert("type".to_string(), Value::Null);
    map.insert("deliveredAt".to_string(), Value::Null);
    map.insert("readAt".to_string(), Value::Null);
    let rec = roundtrip::<MailRecord>(&with_nulls);
    assert_eq!(rec.type_field, Some(None));
    assert_eq!(rec.delivered_at, Some(None));
    let serialized = serde_json::to_value(&rec).expect("serialize");
    let obj = serialized.as_object().expect("object");
    assert_eq!(obj.get("type"), Some(&Value::Null));
    assert_eq!(obj.get("deliveredAt"), Some(&Value::Null));
}

#[test]
fn unknown_mail_type_and_state_are_preserved() {
    let mut orig = base_local_mail();
    let map = orig.as_object_mut().expect("object");
    map.insert(
        "type".to_string(),
        Value::String("future_custom_event".to_string()),
    );
    map.insert("state".to_string(), Value::String("escalated".to_string()));
    let rec = roundtrip::<MailRecord>(&orig);
    assert_eq!(
        rec.type_field,
        Some(Some(MailType::Other("future_custom_event".to_string())))
    );
    assert_eq!(
        rec.type_field
            .as_ref()
            .and_then(|o| o.as_ref())
            .map(MailType::as_str),
        Some("future_custom_event")
    );
    assert_eq!(rec.state, MailState::Other("escalated".to_string()));
    assert_eq!(rec.state.as_str(), "escalated");
}

#[test]
fn schedule_file_all_trigger_kinds_round_trip() {
    fn task(id: &str, trigger: Value) -> Value {
        json!({
            "id": id,
            "name": format!("synthetic-{id}"),
            "to": "leader",
            "message": "synthetic schedule body",
            "trigger": trigger,
            "enabled": true,
            "nextRunAt": null,
            "createdAt": "2024-01-01T00:00:00.000Z",
            "updatedAt": "2024-01-01T00:00:00.000Z",
            "runCount": 0,
            "lastRunAt": null,
            "lastStatus": null,
            "lastMailId": null,
            "lastError": null,
            "completedAt": null
        })
    }
    let orig = json!({
        "version": 1,
        "tasks": [
            task("once-at", json!({"kind": "once_at", "runAt": "2030-01-01T00:00:00.000Z"})),
            task("once-delay", json!({"kind": "once_delay", "delayMinutes": 45})),
            task("daily", json!({"kind": "daily", "hour": 9, "minute": 30})),
            task("weekly", json!({"kind": "weekly", "weekdays": [1, 3, 5], "hour": 8, "minute": 0})),
            task("monthly", json!({"kind": "monthly", "dayOfMonth": 15, "hour": 7, "minute": 15})),
            task("future", json!({"kind": "cron_v9", "cronExpr": "0 0 * * *", "futureN": 1}))
        ]
    });
    let file = roundtrip::<ScheduleFile>(&orig);
    assert_eq!(file.tasks.len(), 6);
    assert!(matches!(
        file.tasks[0].trigger,
        ScheduleTrigger::OnceAt { .. }
    ));
    assert!(matches!(
        file.tasks[1].trigger,
        ScheduleTrigger::OnceDelay {
            delay_minutes: Some(45),
            ..
        }
    ));
    assert!(matches!(
        file.tasks[2].trigger,
        ScheduleTrigger::Daily {
            hour: 9,
            minute: 30,
            ..
        }
    ));
    assert!(matches!(
        &file.tasks[3].trigger,
        ScheduleTrigger::Weekly { weekdays, .. } if weekdays == &vec![1, 3, 5]
    ));
    assert!(matches!(
        file.tasks[4].trigger,
        ScheduleTrigger::Monthly {
            day_of_month: 15,
            ..
        }
    ));
    match &file.tasks[5].trigger {
        ScheduleTrigger::Other(map) => {
            assert_eq!(map.get("kind").and_then(Value::as_str), Some("cron_v9"));
            assert!(map.contains_key("cronExpr"));
        }
        other => panic!("unknown trigger kind must stay Other, got {other:?}"),
    }
    assert_eq!(file.tasks[0].trigger.kind_str(), "once_at");
    assert_eq!(file.tasks[5].trigger.kind_str(), "cron_v9");
}

#[test]
fn core_idempotency_file_round_trips() {
    let key = "mail.send\u{0}synthetic-key".to_string();
    let orig = json!({
        "version": 1,
        "entries": {
            key: {
                "method": "mail.send",
                "key": "synthetic-key",
                "payloadHash": "synthetic-hash",
                "value": {"id": "synthetic-mail", "deduped": false},
                "createdAt": 1700000000000i64,
                "expiresAt": 1700086400000i64
            }
        }
    });
    let file = roundtrip::<CoreIdempotencyFile>(&orig);
    let entry = file.entries.values().next().expect("one entry");
    assert_eq!(entry.method, "mail.send");
    assert_eq!(entry.payload_hash, "synthetic-hash");
    // The `hash` alias reads the same field.
    let aliased: codinghub_rpc_types::IdempotencyEntry = serde_json::from_value(json!({
        "method": "ops.exec",
        "key": "k",
        "hash": "alias-hash",
        "value": null,
        "createdAt": 1,
        "expiresAt": 2
    }))
    .expect("hash alias must parse");
    assert_eq!(aliased.payload_hash, "alias-hash");
}

#[test]
fn mail_stuck_ledger_round_trips() {
    let orig = json!({
        "v": 1,
        "reminders": [
            {
                "key": "synthetic-key-1",
                "event": "escalated",
                "role": "supervisor",
                "reason": "synthetic stuck",
                "ids": ["C1-synthetic", "C2-synthetic"],
                "at": 1700000000000i64,
                "via": "codinghub"
            },
            {
                "key": "synthetic-key-2",
                "event": "escalated",
                "role": "leader",
                "reason": "synthetic stuck 2",
                "ids": ["C3-synthetic"],
                "at": 1700000060000i64,
                "via": "demo-project",
                "term": "t-synthetic",
                "osc": true,
                "lastOscAt": 1700000061000i64,
                "oscReason": "synthetic osc reason"
            }
        ]
    });
    let ledger = roundtrip::<MailStuckLedger>(&orig);
    assert_eq!(ledger.reminders.len(), 2);
    assert_eq!(ledger.reminders[0].term, None);
    assert_eq!(ledger.reminders[1].osc, Some(Some(true)));
    assert_eq!(ledger.reminders[1].last_osc_at, Some(Some(1700000061000)));
}

#[test]
fn subcli_meta_full_shape_round_trips() {
    let orig = json!({
        "job": "subcli2-20261224-000000-abcd",
        "subcli": "synthetic-sub",
        "parentName": "supervisor2",
        "parentTerm": "t-parent",
        "parentNativeId": "native-parent",
        "backend": "herdr",
        "backendReason": "synthetic reason",
        "parentPosition": "supervisor",
        "network": null,
        "effectiveNetwork": true,
        "cli": "claude",
        "model": "synthetic-model",
        "effort": "high",
        "role": "write",
        "title": "synthetic title",
        "rust": true,
        "rustReason": null,
        "cwd": "/synthetic/worktree",
        "repo": "repo",
        "worktree": "/synthetic/worktree",
        "branch": "subcli/subcli2-20261224-000000-abcd",
        "baseSha": "synthetic-base-sha",
        "baseBranch": "main",
        "seededPaths": ["crates/Cargo.toml"],
        "dirtyBase": false,
        "worktreePort": 7311,
        "worktreeSetup": null,
        "worktreeTeardown": null,
        "status": "merged",
        "reason": null,
        "attempts": 1,
        "maxAttempts": 3,
        "timeoutMinutes": 60,
        "stallMinutes": 10,
        "verify": ["cargo test -p synthetic"],
        "files": ["crates/codinghub-rpc-types/**"],
        "sessionId": "synthetic-session",
        "runnerPid": 4242,
        "childPid": 4243,
        "tmuxSocket": null,
        "tmuxSession": null,
        "tmuxWindow": null,
        "tmuxPaneId": null,
        "tmuxTarget": null,
        "herdrAddress": "t-child",
        "herdrName": "subcli2-20261224-000000-abcd",
        "herdrParent": "t-parent",
        "herdrLabels": {"job": "subcli2-20261224-000000-abcd", "kind": "subcli", "project": "synthetic"},
        "createdAt": "2024-01-01T00:00:00.000Z",
        "startedAt": "2024-01-01T00:01:00.000Z",
        "endedAt": "2024-01-01T01:00:00.000Z",
        "notify": "mail",
        "mailId": "C900-synthetic",
        "usage": {
            "input": 100,
            "output": 50,
            "cacheRead": 10,
            "cacheWrite": 5,
            "reasoning": 3,
            "totalTokens": 168,
            "cost": 0
        },
        "verifyResults": [
            {"cmd": "cargo test -p synthetic", "durationMs": 1234, "exitCode": 0, "timedOut": false}
        ],
        "outOfScopeFiles": [],
        "changedFiles": ["crates/codinghub-rpc-types/src/lib.rs"],
        "diffStat": "1 file changed",
        "errorMessage": null,
        "resumeMessage": null,
        "checkpoint": {
            "baseHead": "synthetic-base-head",
            "branch": "subcli/subcli2-20261224-000000-abcd",
            "createdAt": "2024-01-01T00:02:00.000Z",
            "mergedSha": "synthetic-merged-sha",
            "subject": "synthetic checkpoint subject"
        },
        "mergedAt": "2024-01-01T02:00:00.000Z",
        "mergedSha": "synthetic-merged-sha",
        "discardedAt": null,
        "adoptions": [
            {"from": "supervisor", "to": "supervisor2", "by": "leader", "at": "2024-01-01T03:00:00.000Z"}
        ],
        "futureMetaField": "keep-me"
    });
    let meta = roundtrip::<codinghub_rpc_types::SubcliJobMeta>(&orig);
    assert_eq!(meta.role, SubcliRole::Write);
    assert_eq!(meta.status, "merged");
    assert_eq!(meta.worktree_port, Some(Some(7311)));
    assert_eq!(meta.network, Some(None));
    let checkpoint = meta
        .checkpoint
        .as_ref()
        .and_then(|o| o.as_ref())
        .expect("checkpoint present");
    assert_eq!(checkpoint.branch, "subcli/subcli2-20261224-000000-abcd");
    let labels = meta
        .herdr_labels
        .as_ref()
        .and_then(|o| o.as_ref())
        .expect("herdr labels present");
    assert_eq!(labels.kind, "subcli");
    assert_eq!(meta.verify_results.len(), 1);
    assert_eq!(meta.verify_results[0].exit_code, 0);
    assert_eq!(meta.usage.total_tokens, 168);
    assert_eq!(meta.usage.cost, ScalarValue::Int(0));
    let adoptions = meta
        .adoptions
        .as_ref()
        .and_then(|o| o.as_ref())
        .expect("adoptions present");
    assert_eq!(adoptions.len(), 1);
    assert!(meta.extra.contains_key("futureMetaField"));

    // Float cost survives as a float.
    let mut float_cost = orig.clone();
    float_cost
        .as_object_mut()
        .expect("object")
        .get_mut("usage")
        .expect("usage")
        .as_object_mut()
        .expect("usage object")
        .insert("cost".to_string(), json!(1.25));
    let meta = roundtrip::<codinghub_rpc_types::SubcliJobMeta>(&float_cost);
    assert_eq!(meta.usage.cost, ScalarValue::Float(1.25));
}

#[test]
fn subcli_enriched_meta_round_trips() {
    let orig = json!({
        "job": "subcli2-synthetic",
        "subcli": "synthetic-sub",
        "parentName": "supervisor",
        "parentTerm": "t-parent",
        "parentNativeId": "native-parent",
        "cli": "claude",
        "model": "synthetic-model",
        "effort": "",
        "role": "read",
        "title": "synthetic",
        "rust": false,
        "rustReason": null,
        "cwd": "/synthetic",
        "repo": "repo",
        "seededPaths": [],
        "dirtyBase": false,
        "status": "running",
        "reason": null,
        "attempts": 0,
        "maxAttempts": 3,
        "timeoutMinutes": 30,
        "stallMinutes": 10,
        "verify": [],
        "files": [],
        "sessionId": null,
        "runnerPid": 111,
        "childPid": null,
        "tmuxSocket": null,
        "tmuxSession": null,
        "tmuxWindow": null,
        "tmuxPaneId": null,
        "tmuxTarget": null,
        "herdrAddress": "t-child",
        "herdrName": "synthetic",
        "herdrParent": "t-parent",
        "createdAt": "2024-01-01T00:00:00.000Z",
        "startedAt": "2024-01-01T00:00:00.000Z",
        "endedAt": null,
        "notify": "none",
        "mailId": null,
        "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "reasoning": 0, "totalTokens": 0, "cost": 0},
        "verifyResults": [],
        "outOfScopeFiles": [],
        "changedFiles": [],
        "diffStat": "",
        "errorMessage": null,
        "resumeMessage": null,
        "tmuxPaneMatched": true,
        "tmuxPaneAlive": true,
        "runnerAlive": true,
        "paneAlive": true,
        "windowAlive": false,
        "orphaned": false,
        "displayStatus": "running"
    });
    let enriched = roundtrip::<SubcliEnrichedJobMeta>(&orig);
    assert_eq!(enriched.meta.job, "subcli2-synthetic");
    assert_eq!(enriched.tmux_pane_alive, Some(true));
    assert_eq!(enriched.orphaned, Some(false));
    assert_eq!(enriched.display_status, Some(Some("running".to_string())));
}

#[test]
fn seat_runtime_kickoff_overlimit_settings_projects_round_trip() {
    let seat_runtime = json!({
        "members": {
            "leader": {
                "effort": "high",
                "model": "synthetic-model",
                "nativeId": "native-leader",
                "readAt": "2024-01-01T00:00:00.000Z"
            },
            "supervisor": {
                "effort": null,
                "model": null,
                "nativeId": null,
                "readAt": null
            }
        },
        "updatedAt": "2024-01-01T00:00:00.000Z"
    });
    let file = roundtrip::<SeatRuntimeFile>(&seat_runtime);
    let leader = file.members.get("leader").expect("leader member");
    assert_eq!(leader.model, Some(Some("synthetic-model".to_string())));
    let supervisor = file.members.get("supervisor").expect("supervisor member");
    assert_eq!(supervisor.model, Some(None));

    let kickoff = json!({
        "stage": "185-synthetic",
        "members": {
            "supervisor2": {
                "at": "2024-01-01T00:00:00.000Z",
                "by": "leader",
                "id": null
            }
        }
    });
    let file = roundtrip::<SubcliKickoffFile>(&kickoff);
    let member = file.members.get("supervisor2").expect("kickoff member");
    assert_eq!(member.id, Some(None));
    assert_eq!(member.by, Some(Some("leader".to_string())));

    let overlimit = json!({
        "v": 1,
        "seats": {
            "leader": {
                "role": "leader",
                "position": "leader",
                "boundNativeId": "native-leader",
                "thresholdBytes": 1048576,
                "requireBytes": 1153434,
                "lastMeasuredBytes": 1258291,
                "lastRatio": 1.2,
                "metricLabel": "1.2 MB",
                "tier": "require",
                "observedBusyAtMs": null,
                "adviseSentAtMs": 1700000000000i64,
                "requireLetterId": "C1-synthetic",
                "requireSentAtMs": 1700000060000i64,
                "requireDeliveredAtMs": null,
                "leaderNotifiedAtMs": null,
                "holdActive": true,
                "exemptHold": false
            }
        }
    });
    let file = roundtrip::<RotateOverlimitFile>(&overlimit);
    let seat = file.seats.get("leader").expect("overlimit seat");
    assert_eq!(seat.tier, "require");
    assert!(seat.hold_active);
    assert!((seat.last_ratio - 1.2).abs() < f64::EPSILON);

    let settings = json!({
        "warnEnabled": true,
        "agyDbMb": 50,
        "agyJsonlMb": 8,
        "jsonlMb": 16,
        "zcodeRssMb": 2000,
        "warnCooldownMin": 60,
        "prepareTimeoutMin": 3,
        "maxPrepareRetries": 2,
        "switchDeadlockMin": 5,
        "autoRotateProjects": ["/synthetic/project"]
    });
    let parsed = roundtrip::<RotateSettings>(&settings);
    assert_eq!(parsed.jsonl_mb, 16);
    assert!(parsed.extra.contains_key("autoRotateProjects"));

    let projects = json!({
        "version": 2,
        "projects": [
            {
                "dir": "/synthetic/project",
                "mode": "M",
                "time": "2024-01-01",
                "registeredAt": "2024-01-01T00:00:00.000Z",
                "updatedAt": "2024-01-02T00:00:00.000Z"
            }
        ]
    });
    let file = roundtrip::<ProjectsFile>(&projects);
    assert_eq!(file.projects[0].dir, "/synthetic/project");
    assert_eq!(file.version, 2);
}

#[test]
fn rotate_lock_and_stash_meta_round_trip() {
    let lock = json!({
        "pid": 4242,
        "startedAt": 1700000000000i64,
        "phaseStartedAt": 1700000001000i64,
        "heartbeatAt": 1700000002000i64,
        "rotateId": "rotate-synthetic",
        "mode": "auto",
        "phase": "preparing",
        "retryCount": 0,
        "oldNativeId": null,
        "hcTerm": "t-synthetic",
        "engine": "claude",
        "target": {"engine": "codex", "model": "synthetic-model"}
    });
    let parsed = roundtrip::<RotateLock>(&lock);
    assert_eq!(parsed.phase, "preparing");
    assert_eq!(parsed.old_native_id, Some(None));
    let target = parsed
        .target
        .as_ref()
        .and_then(|o| o.as_ref())
        .expect("target present");
    assert_eq!(target.engine, Some(Some("codex".to_string())));

    let stash = json!({
        "v": 1,
        "stashId": "t-syn-1700000000000-draft",
        "role": "leader",
        "term": null,
        "engine": null,
        "createdAt": 1700000000000i64,
        "state": "stashed",
        "mailId": null,
        "chars": 12,
        "sha256": "synthetic-sha",
        "confirmedDraft": true
    });
    let parsed = roundtrip::<MailStashMeta>(&stash);
    assert_eq!(parsed.state, MailState::Other("stashed".to_string()));
    assert_eq!(parsed.confirmed_draft, Some(Some(true)));
}

#[test]
fn ledger_params_keep_unknown_category_and_scalar_selector() {
    let orig = json!({
        "projectRoot": "/synthetic/project",
        "category": "future_category",
        "selector": 123,
        "latest": 5
    });
    let params = roundtrip::<LedgerReadParams>(&orig);
    assert_eq!(
        params.category,
        Some(LedgerCategory::Other("future_category".to_string()))
    );
    assert_eq!(params.selector, Some(ScalarValue::Int(123)));
    assert_eq!(params.latest, Some(5));

    let float_selector = json!({"category": "tasks", "selector": 1.5});
    let params = roundtrip::<LedgerReadParams>(&float_selector);
    assert_eq!(params.selector, Some(ScalarValue::Float(1.5)));
    assert_eq!(params.category, Some(LedgerCategory::Tasks));
}

#[test]
fn seat_record_unknown_state_and_gate_snapshot_round_trip() {
    let record = json!({
        "projectRoot": "/synthetic/project",
        "seat": "leader",
        "position": "leader",
        "terminal": "t-synthetic",
        "terminalName": "leader",
        "engine": "claude",
        "nativeId": "native-leader",
        "terminalLive": true,
        "state": "future_state",
        "reasons": ["synthetic"],
        "foregroundBusy": false,
        "mailDeliverable": true,
        "blockedReason": null,
        "errorDetail": null,
        "unknownReason": null,
        "herdrRawState": "live",
        "herdrRecordIds": [],
        "watchArmed": true,
        "runningSubclis": 0,
        "runningNativeSubagents": 0,
        "runningBgCommands": 0,
        "unattributedPids": [],
        "stateSinceMs": 1700000000000i64,
        "lastStoppedAtMs": null,
        "updatedAtMs": 1700000001000i64,
        "probeTier": "full",
        "needsDecision": false,
        "decisionQuestion": null
    });
    let parsed = roundtrip::<SeatStateRecord>(&record);
    assert_eq!(parsed.state, SeatState::Other("future_state".to_string()));

    let snapshot = json!({
        "now": 1700000000000i64,
        "panes": {
            "t-synthetic": {
                "phase": "locked",
                "until": null,
                "locked": true,
                "epoch": 3,
                "lastTypedAt": null,
                "rotating": false,
                "lockCode": "mail_delivering"
            }
        },
        "connections": [
            {
                "id": "conn-synthetic",
                "presenceActive": true,
                "attached": ["t-synthetic"],
                "watched": [],
                "conversationWatch": [],
                "lastFrameAt": null,
                "failed": false
            }
        ]
    });
    let parsed = roundtrip::<codinghub_rpc_types::GateSnapshot>(&snapshot);
    let pane = parsed.panes.get("t-synthetic").expect("pane");
    assert_eq!(pane.phase.as_str(), "locked");
    assert_eq!(pane.lock_code, Some(Some("mail_delivering".to_string())));
}

#[test]
fn extensible_enum_macro_contract() {
    extensible_string_enum! {
        /// Synthetic test enum (local fixture only).
        pub enum WidgetKind {
            Alpha => "alpha",
            Beta => "beta"
        }
    }
    assert_eq!(WidgetKind::known_values(), &["alpha", "beta"]);
    assert_eq!(WidgetKind::default(), WidgetKind::Alpha);
    assert_eq!(WidgetKind::from("beta".to_string()), WidgetKind::Beta);
    assert_eq!(
        WidgetKind::from("gamma"),
        WidgetKind::Other("gamma".to_string())
    );
    assert_eq!(WidgetKind::Beta.to_string(), "beta");
    assert_eq!(WidgetKind::Other("gamma".to_string()).as_str(), "gamma");
    let parsed: WidgetKind =
        serde_json::from_str("\"future_widget\"").expect("unknown enum value parses");
    assert_eq!(parsed, WidgetKind::Other("future_widget".to_string()));
    let serialized = serde_json::to_string(&parsed).expect("serialize");
    assert_eq!(serialized, "\"future_widget\"");
}

#[test]
fn c1400_added_dtos_round_trip() {
    let wd_start = json!({"projectRoot": "/tmp/demo", "noInitialTick": true});
    roundtrip::<codinghub_rpc_types::WatchdogStartParams>(&wd_start);
    let wd_stop = json!({"projectRoot": "/tmp/demo"});
    roundtrip::<codinghub_rpc_types::WatchdogStopParams>(&wd_stop);
    let wd_res = json!({
        "ok": true, "dir": "/tmp/demo", "mode": "M",
        "existed": false, "removed": true, "count": 1, "initialTickRan": true
    });
    roundtrip::<codinghub_rpc_types::WatchdogLifecycleResult>(&wd_res);

    let seat_env_p = json!({"projectRoot": "/tmp/demo", "all": false});
    roundtrip::<codinghub_rpc_types::SeatEnvParams>(&seat_env_p);
    let seat_env_r = json!({
        "ok": true,
        "projects": [{"ok": true, "root": "/tmp/demo", "changed": true, "count": 2, "labelsUpdated": ["t1"], "error": null}]
    });
    roundtrip::<codinghub_rpc_types::SeatEnvResult>(&seat_env_r);

    let rsearch_p = json!({"role": "leader", "keyword": "foo", "limit": 20});
    roundtrip::<codinghub_rpc_types::RotateSearchParams>(&rsearch_p);
    let rsearch_r = json!({
        "keyword": "foo", "limit": 20,
        "hits": [{"file": "archive/a.md", "line": 12, "snippet": "foo bar"}]
    });
    roundtrip::<codinghub_rpc_types::RotateSearchResult>(&rsearch_r);

    roundtrip::<codinghub_rpc_types::SubcliResumeParams>(&json!({"job": "j1", "message": "go"}));
    roundtrip::<codinghub_rpc_types::SubcliResumeResult>(&json!({"ok": true, "job": "j1", "status": "running"}));
    roundtrip::<codinghub_rpc_types::SubcliCancelParams>(&json!({"job": "j1"}));
    roundtrip::<codinghub_rpc_types::SubcliCancelResult>(&json!({"ok": true, "job": "j1", "status": "cancelled"}));
    roundtrip::<codinghub_rpc_types::SubcliMergeParams>(&json!({"job": "j1", "message": "m", "force": false}));
    roundtrip::<codinghub_rpc_types::SubcliMergeResult>(&json!({"ok": true, "job": "j1", "mergedSha": "abc", "status": "merged"}));
    roundtrip::<codinghub_rpc_types::SubcliDiscardParams>(&json!({"job": "j1"}));
    roundtrip::<codinghub_rpc_types::SubcliDiscardResult>(&json!({"ok": true, "job": "j1", "status": "discarded"}));
    roundtrip::<codinghub_rpc_types::SubcliReapParams>(&json!({"projectRoot": "/tmp/demo"}));
    roundtrip::<codinghub_rpc_types::SubcliReapResult>(&json!({
        "reaped": [{"job": "j1", "subcli": "subcli2", "parentName": "supervisor", "reason": "runner_died", "notify": "mail", "mailId": null}]
    }));
    roundtrip::<codinghub_rpc_types::SubcliKickoffParams>(&json!({"stage": "185", "to": "supervisor", "id": "C1400"}));
    roundtrip::<codinghub_rpc_types::SubcliKickoffResult>(&json!({"ok": true, "stage": "185-demo", "to": "supervisor", "id": "C1400"}));
    roundtrip::<codinghub_rpc_types::SubcliAdoptParams>(&json!({"job": "j1", "to": "supervisor2"}));
    roundtrip::<codinghub_rpc_types::SubcliAdoptResult>(&json!({"ok": true, "job": "j1", "from": "supervisor", "to": "supervisor2", "by": "leader"}));
    roundtrip::<codinghub_rpc_types::SubcliWorktreeCreateParams>(&json!({"title": "demo", "repo": "crates/x", "allowDirtyBase": true}));
    roundtrip::<codinghub_rpc_types::SubcliWorktreeCreateResult>(&json!({"job": "j1", "worktree": "/tmp/wt", "branch": "subcli/j1", "baseSha": "deadbeef", "baseBranch": "main", "worktreePort": null}));
    roundtrip::<codinghub_rpc_types::SubcliAttachInfoParams>(&json!({"job": "j1"}));
    roundtrip::<codinghub_rpc_types::SubcliAttachInfoResult>(&json!({"job": "j1", "backend": "herdr", "herdrTarget": "t1"}));
}
