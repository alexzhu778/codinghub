//! Lifecycle records and DTOs: schedules, core idempotency, rotate,
//! watchdog, revive and the decision ledger.
//!
//! Sources: `core/l2/schedules.mjs:29,199-520` and the real
//! `work/runtime/schedules.json`; `core/l2/idempotency.mjs:25-166` and the
//! real `work/runtime/core-idempotency.json`; `scripts/rotate.mjs`,
//! `scripts/rotate-config.mjs`, `scripts/rotate-overlimit.mjs` and
//! `initializer/src/server.mjs` rotate/watchdog/portal endpoints;
//! `scripts/revive.mjs` atomic lock owner file; `scripts/decision.mjs`
//! lock/claim files. Unknown fields and unknown trigger kinds round-trip
//! verbatim.

use crate::common::{ExtraFields, double_option};
use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// Best-effort integer extraction for schedule trigger fields: accepts
/// JSON integers (and u64s that fit in i64); anything else is `None` so the
/// caller can fall back to the lossless `Other` representation.
fn json_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        _ => None,
    }
}

/// Removes `key` from `map` when present. Returns whether it was present.
fn shift_remove_key(map: &mut ExtraFields, key: &str) -> bool {
    map.shift_remove(key).is_some()
}

/// Schedule trigger (`core/l2/schedules.mjs:29` kinds `once_at`,
/// `once_delay`, `daily`, `weekly`, `monthly`).
///
/// Custom serde keeps unknown kinds — and known kinds whose fields have
/// unexpected types — as `Other(map)` with the full original object, so any
/// trigger round-trips losslessly.
#[derive(Debug, Clone, PartialEq)]
pub enum ScheduleTrigger {
    /// `{"kind":"once_at","runAt":<ISO string>}`.
    OnceAt {
        /// Fire-at timestamp (ISO string).
        run_at: String,
        /// Remaining unknown fields.
        extra: ExtraFields,
    },
    /// `{"kind":"once_delay","delayMinutes":N}` (hours/minutes tolerated).
    OnceDelay {
        /// Total delay in minutes.
        delay_minutes: Option<i64>,
        /// Hour component when expressed separately.
        hours: Option<i64>,
        /// Minute component when expressed separately.
        minutes: Option<i64>,
        /// Remaining unknown fields.
        extra: ExtraFields,
    },
    /// `{"kind":"daily","hour":H,"minute":M}`.
    Daily {
        /// Hour of day (local).
        hour: i64,
        /// Minute of hour.
        minute: i64,
        /// Remaining unknown fields.
        extra: ExtraFields,
    },
    /// `{"kind":"weekly","weekdays":[...],"hour":H,"minute":M}`.
    Weekly {
        /// Weekdays, 0=Sunday .. 6=Saturday.
        weekdays: Vec<i64>,
        /// Hour of day (local).
        hour: i64,
        /// Minute of hour.
        minute: i64,
        /// Remaining unknown fields.
        extra: ExtraFields,
    },
    /// `{"kind":"monthly","dayOfMonth":D,"hour":H,"minute":M}`.
    Monthly {
        /// Day of month (clamped to the month length by the engine).
        day_of_month: i64,
        /// Hour of day (local).
        hour: i64,
        /// Minute of hour.
        minute: i64,
        /// Remaining unknown fields.
        extra: ExtraFields,
    },
    /// Unknown/future trigger kind: the complete original object.
    Other(ExtraFields),
}

impl ScheduleTrigger {
    /// Returns the wire `kind` string (`""` when an `Other` map has none).
    pub fn kind_str(&self) -> &str {
        match self {
            Self::OnceAt { .. } => "once_at",
            Self::OnceDelay { .. } => "once_delay",
            Self::Daily { .. } => "daily",
            Self::Weekly { .. } => "weekly",
            Self::Monthly { .. } => "monthly",
            Self::Other(map) => map.get("kind").and_then(Value::as_str).unwrap_or_default(),
        }
    }
}

impl Default for ScheduleTrigger {
    fn default() -> Self {
        Self::Other(ExtraFields::new())
    }
}

impl Serialize for ScheduleTrigger {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut out: ExtraFields = ExtraFields::new();
        match self {
            Self::OnceAt { run_at, extra } => {
                out.insert("kind".to_string(), Value::String("once_at".to_string()));
                out.insert("runAt".to_string(), Value::String(run_at.clone()));
                for (k, v) in extra {
                    out.insert(k.clone(), v.clone());
                }
            }
            Self::OnceDelay {
                delay_minutes,
                hours,
                minutes,
                extra,
            } => {
                out.insert("kind".to_string(), Value::String("once_delay".to_string()));
                if let Some(v) = delay_minutes {
                    out.insert("delayMinutes".to_string(), Value::from(*v));
                }
                if let Some(v) = hours {
                    out.insert("hours".to_string(), Value::from(*v));
                }
                if let Some(v) = minutes {
                    out.insert("minutes".to_string(), Value::from(*v));
                }
                for (k, v) in extra {
                    out.insert(k.clone(), v.clone());
                }
            }
            Self::Daily {
                hour,
                minute,
                extra,
            } => {
                out.insert("kind".to_string(), Value::String("daily".to_string()));
                out.insert("hour".to_string(), Value::from(*hour));
                out.insert("minute".to_string(), Value::from(*minute));
                for (k, v) in extra {
                    out.insert(k.clone(), v.clone());
                }
            }
            Self::Weekly {
                weekdays,
                hour,
                minute,
                extra,
            } => {
                out.insert("kind".to_string(), Value::String("weekly".to_string()));
                out.insert(
                    "weekdays".to_string(),
                    Value::Array(weekdays.iter().map(|d| Value::from(*d)).collect()),
                );
                out.insert("hour".to_string(), Value::from(*hour));
                out.insert("minute".to_string(), Value::from(*minute));
                for (k, v) in extra {
                    out.insert(k.clone(), v.clone());
                }
            }
            Self::Monthly {
                day_of_month,
                hour,
                minute,
                extra,
            } => {
                out.insert("kind".to_string(), Value::String("monthly".to_string()));
                out.insert("dayOfMonth".to_string(), Value::from(*day_of_month));
                out.insert("hour".to_string(), Value::from(*hour));
                out.insert("minute".to_string(), Value::from(*minute));
                for (k, v) in extra {
                    out.insert(k.clone(), v.clone());
                }
            }
            Self::Other(map) => return map.serialize(serializer),
        }
        out.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ScheduleTrigger {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let mut map = ExtraFields::deserialize(deserializer)?;
        let kind = map.get("kind").and_then(Value::as_str).map(str::to_string);
        match kind.as_deref() {
            Some("once_at") => {
                let run_at = map.get("runAt").and_then(Value::as_str).map(str::to_string);
                match run_at {
                    Some(run_at) => {
                        shift_remove_key(&mut map, "kind");
                        shift_remove_key(&mut map, "runAt");
                        Ok(Self::OnceAt { run_at, extra: map })
                    }
                    None => Ok(Self::Other(map)),
                }
            }
            Some("once_delay") => {
                let delay = map.get("delayMinutes").map(json_int);
                let hours = map.get("hours").map(json_int);
                let minutes = map.get("minutes").map(json_int);
                let well_typed = [delay, hours, minutes]
                    .iter()
                    .all(|v| matches!(v, None | Some(Some(_))));
                if !well_typed {
                    return Ok(Self::Other(map));
                }
                shift_remove_key(&mut map, "kind");
                shift_remove_key(&mut map, "delayMinutes");
                shift_remove_key(&mut map, "hours");
                shift_remove_key(&mut map, "minutes");
                Ok(Self::OnceDelay {
                    delay_minutes: delay.flatten(),
                    hours: hours.flatten(),
                    minutes: minutes.flatten(),
                    extra: map,
                })
            }
            Some("daily") => {
                let hour = map.get("hour").and_then(json_int);
                let minute = map.get("minute").and_then(json_int);
                match (hour, minute) {
                    (Some(hour), Some(minute)) => {
                        shift_remove_key(&mut map, "kind");
                        shift_remove_key(&mut map, "hour");
                        shift_remove_key(&mut map, "minute");
                        Ok(Self::Daily {
                            hour,
                            minute,
                            extra: map,
                        })
                    }
                    _ => Ok(Self::Other(map)),
                }
            }
            Some("weekly") => {
                let hour = map.get("hour").and_then(json_int);
                let minute = map.get("minute").and_then(json_int);
                let weekdays = map.get("weekdays").and_then(|v| match v {
                    Value::Array(items) => {
                        let mut days = Vec::with_capacity(items.len());
                        for item in items {
                            days.push(json_int(item)?);
                        }
                        Some(days)
                    }
                    _ => None,
                });
                match (weekdays, hour, minute) {
                    (Some(weekdays), Some(hour), Some(minute)) => {
                        shift_remove_key(&mut map, "kind");
                        shift_remove_key(&mut map, "weekdays");
                        shift_remove_key(&mut map, "hour");
                        shift_remove_key(&mut map, "minute");
                        Ok(Self::Weekly {
                            weekdays,
                            hour,
                            minute,
                            extra: map,
                        })
                    }
                    _ => Ok(Self::Other(map)),
                }
            }
            Some("monthly") => {
                let day = map.get("dayOfMonth").and_then(json_int);
                let hour = map.get("hour").and_then(json_int);
                let minute = map.get("minute").and_then(json_int);
                match (day, hour, minute) {
                    (Some(day_of_month), Some(hour), Some(minute)) => {
                        shift_remove_key(&mut map, "kind");
                        shift_remove_key(&mut map, "dayOfMonth");
                        shift_remove_key(&mut map, "hour");
                        shift_remove_key(&mut map, "minute");
                        Ok(Self::Monthly {
                            day_of_month,
                            hour,
                            minute,
                            extra: map,
                        })
                    }
                    _ => Ok(Self::Other(map)),
                }
            }
            _ => Ok(Self::Other(map)),
        }
    }
}

fn default_true() -> bool {
    true
}

/// One scheduled task in `work/runtime/schedules.json`
/// (`core/l2/schedules.mjs` store shape; 15 real fields).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleTask {
    /// Task id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Recipient mailbox role.
    pub to: String,
    /// Mail message body template.
    pub message: String,
    /// Trigger definition.
    #[serde(default)]
    pub trigger: ScheduleTrigger,
    /// Whether the task is enabled (defaults to `true` when omitted on upsert, matching JS `schedules.mjs`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Next planned run (ISO string, may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub next_run_at: Option<Option<String>>,
    /// Creation timestamp (ISO string).
    pub created_at: String,
    /// Last update timestamp (ISO string).
    pub updated_at: String,
    /// Completed run count.
    pub run_count: i64,
    /// Last run timestamp (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_run_at: Option<Option<String>>,
    /// Last run status (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_status: Option<Option<String>>,
    /// Last delivered mail id (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_mail_id: Option<Option<String>>,
    /// Last delivery error (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_error: Option<Option<String>>,
    /// Completion timestamp for one-shot tasks (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub completed_at: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `work/runtime/schedules.json` file (`{version, tasks}`;
/// `core/l2/schedules.mjs` store).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleFile {
    /// Store schema version.
    pub version: u32,
    /// Scheduled tasks.
    #[serde(default)]
    pub tasks: Vec<ScheduleTask>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.list` params (`core/l3/methods.mjs` `validateScheduleList`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleListParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.list` result (`core/l2/schedules.mjs` `listSchedules`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleListResult {
    /// Project root read from.
    pub project_root: String,
    /// All scheduled tasks.
    #[serde(default)]
    pub tasks: Vec<ScheduleTask>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.upsert` params: a full task object
/// (`core/l3/methods.mjs` `validateScheduleUpsert`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleUpsertParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Task to create or update (validated by the engine).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<ScheduleTask>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.upsert` result (`{task, tasks}`; `core/l2/schedules.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleUpsertResult {
    /// The upserted task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<ScheduleTask>,
    /// All tasks after the upsert.
    #[serde(default)]
    pub tasks: Vec<ScheduleTask>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.delete` params.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleDeleteParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Task id to delete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.delete` result (`{deleted, id, tasks}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleDeleteResult {
    /// Always `true` on success.
    #[serde(default)]
    pub deleted: bool,
    /// Deleted task id.
    pub id: String,
    /// Remaining tasks.
    #[serde(default)]
    pub tasks: Vec<ScheduleTask>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.toggle` params.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleToggleParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Task id to toggle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// New enabled state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.toggle` result (`{task, tasks}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleToggleResult {
    /// The toggled task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<ScheduleTask>,
    /// All tasks after the toggle.
    #[serde(default)]
    pub tasks: Vec<ScheduleTask>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.runNow` params.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleRunNowParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Task id to run immediately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `schedule.runNow` result (`{ok, task, mailId, error}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScheduleRunNowResult {
    /// Whether the immediate run delivered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// The task after the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<ScheduleTask>,
    /// Delivered mail id (explicit `null` on failure).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mail_id: Option<Option<String>>,
    /// Delivery error text (explicit `null` on success).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One core-idempotency store entry
/// (`work/runtime/core-idempotency.json`; `core/l2/idempotency.mjs:25-166`).
/// The payload hash is carried under `payloadHash` (alias `hash` accepted on
/// read, matching the Rust ops-runner store).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IdempotencyEntry {
    /// RPC method the key belongs to.
    pub method: String,
    /// Idempotency key.
    pub key: String,
    /// SHA-256 of the canonical request payload (`payloadHash`, alias `hash`).
    #[serde(alias = "hash")]
    pub payload_hash: String,
    /// Cached result value.
    #[serde(default)]
    pub value: Value,
    /// Creation timestamp (ms).
    pub created_at: i64,
    /// Expiry timestamp (ms).
    pub expires_at: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `work/runtime/core-idempotency.json` file (`{version, entries}`;
/// `core/l2/idempotency.mjs` store).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CoreIdempotencyFile {
    /// Store schema version.
    pub version: u32,
    /// Entries keyed by `<method>\0<key>`.
    #[serde(default)]
    pub entries: IndexMap<String, IdempotencyEntry>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Rotate target override stored in the rotate lock (`scripts/rotate.mjs`
/// target construction: optional `engine`/`model`/`effort`/`profile`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateTarget {
    /// Target engine.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Target model.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<Option<String>>,
    /// Target thinking effort.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub effort: Option<Option<String>>,
    /// Target account profile/copy.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `.rotate.lock` file (`work/handoffs/<role>/.rotate.lock`;
/// `scripts/rotate.mjs` `readRotateLock`/`writeRotateLock` field pattern:
/// `{pid, startedAt, phaseStartedAt, mode, phase, retryCount, oldNativeId,
/// hcTerm, engine, blocked?}` plus switch-phase writes).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateLock {
    /// Rotate process pid.
    pub pid: i64,
    /// Lock creation timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub started_at: Option<Option<i64>>,
    /// Current phase start timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub phase_started_at: Option<Option<i64>>,
    /// Last heartbeat timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub heartbeat_at: Option<Option<i64>>,
    /// Rotate operation id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rotate_id: Option<Option<String>>,
    /// Lock mode (`auto`/`force`/future values preserved).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<Option<String>>,
    /// Current phase (`preparing`/`switching`/`awaiting_new`, future phases
    /// preserved).
    pub phase: String,
    /// Prepare retry count.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub retry_count: Option<Option<i64>>,
    /// Native id of the outgoing session.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub old_native_id: Option<Option<String>>,
    /// Locked herdr terminal.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Engine of the outgoing session.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Explicit rotate target override, when requested.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub target: Option<Option<RotateTarget>>,
    /// Pre-captured native id of the incoming session.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_native_id: Option<Option<String>>,
    /// Foreground pid of the incoming session.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_pid: Option<Option<i64>>,
    /// Foreground pid of the outgoing session at switch time.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub old_fg_pid: Option<Option<i64>>,
    /// Whether a watchdog marked this rotate blocked.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub blocked: Option<Option<bool>>,
    /// Blocked timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub blocked_at: Option<Option<i64>>,
    /// Blocked reason text.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub blocked_reason: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Global rotate settings (`~/.config/codinghub/rotate-settings.json`;
/// `scripts/rotate-config.mjs:16-26` `DEFAULT_ROTATE_SETTINGS`, 9 keys).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateSettings {
    /// Whether session-size warnings are enabled.
    pub warn_enabled: bool,
    /// agy database size warning threshold (MB).
    pub agy_db_mb: i64,
    /// agy transcript jsonl warning threshold (MB).
    pub agy_jsonl_mb: i64,
    /// Native jsonl size warning threshold (MB).
    pub jsonl_mb: i64,
    /// zcode RSS warning threshold (MB).
    pub zcode_rss_mb: i64,
    /// Per-seat warning cooldown (minutes).
    pub warn_cooldown_min: i64,
    /// Prepare-phase write timeout (minutes).
    pub prepare_timeout_min: i64,
    /// Max prepare retries.
    pub max_prepare_retries: i64,
    /// Switching-phase deadlock window (minutes).
    pub switch_deadlock_min: i64,
    /// Unknown fields preserved verbatim (e.g. `autoRotateProjects`).
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl Default for RotateSettings {
    /// Defaults mirror `DEFAULT_ROTATE_SETTINGS` in
    /// `scripts/rotate-config.mjs:16-26`.
    fn default() -> Self {
        Self {
            warn_enabled: true,
            agy_db_mb: 50,
            agy_jsonl_mb: 8,
            jsonl_mb: 16,
            zcode_rss_mb: 2000,
            warn_cooldown_min: 60,
            prepare_timeout_min: 3,
            max_prepare_retries: 2,
            switch_deadlock_min: 5,
            extra: ExtraFields::new(),
        }
    }
}

/// `rotate.settingsGet` result (`GET /api/rotate/settings` body minus `ok`
/// plumbing; `initializer/src/server.mjs` settings endpoint).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateSettingsGetResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Current effective settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<RotateSettings>,
    /// Factory defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defaults: Option<RotateSettings>,
    /// Settings file path.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub path: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `rotate.settingsSave` params (partial patch merged over current settings;
/// `scripts/rotate-config.mjs` `writeRotateSettings`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateSettingsSaveParams {
    /// Explicit project root (settings are global; accepted for symmetry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Settings patch (`{settings}` carrier).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<RotateSettings>,
    /// Settings patch (`patch` carrier alias).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<RotateSettings>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Global concurrency limits (`~/.config/codinghub/limits.json`, C1670).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LimitsConfig { pub max_write: i64, pub max_running: i64, pub build_slots: i64 }

/// `limits.get` / `limits.set` result (`GET`/`POST /_init/api/limits`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LimitsGetResult {
    #[serde(skip_serializing_if = "Option::is_none")] pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub limits: Option<LimitsConfig>,
    #[serde(skip_serializing_if = "Option::is_none")] pub defaults: Option<LimitsConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub clamped: Vec<String>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")] pub path: Option<Option<String>>,
    #[serde(flatten)] pub extra: ExtraFields,
}

/// `rotate.trigger`/prepare-family params (`POST /api/rotate/trigger` body;
/// `initializer/src/server.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateTriggerParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory (portal carrier).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Seat role to rotate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Seat name to rotate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Trigger mode (`auto`/`force`/`cancel`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Structured target override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<RotateTarget>,
    /// Flat target engine carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_engine: Option<String>,
    /// Flat target model carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_model: Option<String>,
    /// Flat target effort carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_effort: Option<String>,
    /// Flat target profile carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_profile: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `rotate.capabilities` result (`GET /api/rotate/capabilities`:
/// `{ok, updatedAt, agents}`; `initializer/src/server.mjs`
/// `collectRotateCapabilities`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateCapabilitiesResult {
    /// Whether capability collection succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Capability snapshot timestamp (opaque scalar).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<Option<Value>>,
    /// Agent capability entries (opaque passthrough, engine-defined).
    #[serde(default)]
    pub agents: Vec<Value>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One actively-rotating seat (`GET /_portal/api/rotate/active` `active`
/// entries; `initializer/src/server.mjs` `collectActiveRotates`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateActiveItem {
    /// Project directory basename.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub project: Option<Option<String>>,
    /// Project root.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dir: Option<Option<String>>,
    /// Seat role holding the rotate lock.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Option<String>>,
    /// Roster herdr terminal.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Resolved live pane address (explicit `null` when unresolved).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub address: Option<Option<String>>,
    /// Outgoing engine.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Lifecycle state (`rotating` / `rotating_blocked`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub lifecycle: Option<Option<String>>,
    /// Rotate lock phase.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub phase: Option<Option<String>>,
    /// Rotate lock mode.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<Option<String>>,
    /// Rotate lock start timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub started_at: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One PTY-locked live terminal (`GET /_portal/api/rotate/active` `locks`
/// entries; `initializer/src/server.mjs` `collectActivePtyLocks`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotatePtyLockItem {
    /// Locked terminal name/address.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Terminal address.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub address: Option<Option<String>>,
    /// Terminal name (explicit `null` when absent).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// PTY lock reason label.
    pub reason: String,
    /// PTY lock message label (explicit `null` when absent).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<Option<String>>,
    /// Lock timestamp (ms, explicit `null` when unparseable).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub locked_at: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One over-threshold seat (`GET /_portal/api/rotate/active`
/// `overThresholds` entries; `initializer/src/server.mjs`
/// `collectOverThresholds`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateOverThresholdItem {
    /// Scope (`project` / `standalone`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<Option<String>>,
    /// Project basename (`null` for standalone panes).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub project: Option<Option<String>>,
    /// Project root (`null` for standalone panes).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dir: Option<Option<String>>,
    /// Seat role (`null` for standalone panes).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Option<String>>,
    /// Herdr terminal.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Resolved pane address (explicit `null` when unresolved).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub address: Option<Option<String>>,
    /// Engine id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Measured storage ratio vs the warn threshold.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub ratio: Option<Option<f64>>,
    /// Since timestamp (ms) when the require tier engaged.
    #[serde(default)]
    pub since_ms: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `rotate.active` result (`GET /_portal/api/rotate/active`:
/// `{ok, active, locks, overThresholds}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateActiveResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Actively rotating seats.
    #[serde(default)]
    pub active: Vec<RotateActiveItem>,
    /// PTY-locked terminals.
    #[serde(default)]
    pub locks: Vec<RotatePtyLockItem>,
    /// Over-threshold seats.
    #[serde(default)]
    pub over_thresholds: Vec<RotateOverThresholdItem>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/rotate/cancel` params (`{workspaceId, name}`;
/// `initializer/src/server.mjs` `handlePortalRotateCancel` family).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateCancelHttpParams {
    /// Portal workspace id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Seat name to cancel the rotate for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Seat role carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/rotate/cancel` result (`{ok, workspaceId, name,
/// stdout}` plus failure variants; `initializer/src/server.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateCancelHttpResult {
    /// Whether the cancel succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Portal workspace id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<Option<String>>,
    /// Seat name acted on.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// Captured stdout.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stdout: Option<Option<String>>,
    /// Captured stderr.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stderr: Option<Option<String>>,
    /// Child process exit code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Failure code.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<Option<String>>,
    /// Failure error text.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Whether the child had to be killed after timeout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One hit returned by `rotate.search` (`scripts/rotate.mjs:5954-5973`:
/// `{file, line, snippet}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateSearchHit {
    /// Source archive/handoff file path.
    pub file: String,
    /// 1-based line number inside `file`.
    #[serde(default)]
    pub line: i64,
    /// Matching snippet text.
    pub snippet: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `rotate.search` params (`scripts/rotate.mjs:5954-5973`:
/// `<role> --search <kw> [--limit 1..200] [--project-root]`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateSearchParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Target seat/role whose handoff archive is searched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Search query text.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub query: Option<Option<String>>,
    /// Search keyword alias (`scripts/rotate.mjs` `--search <kw>`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub keyword: Option<Option<String>>,
    /// Maximum hits to return (1..=200 in `scripts/rotate.mjs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `rotate.search` result (`scripts/rotate.mjs:5954-5973`:
/// `{keyword, limit, hits[{file, line, snippet}]}`; retains optional
/// `items`/`results`/`total` for compatibility).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateSearchResult {
    /// Effective search keyword echoed by `rotate.mjs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    /// Effective hit limit echoed by `rotate.mjs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    /// Structured match hits (`scripts/rotate.mjs:5954-5973`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hits: Vec<RotateSearchHit>,
    /// Hits under the `items` key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Value>,
    /// Hits under the `results` key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<Value>,
    /// Total hit count when reported separately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Per-seat rotate-overlimit state entry
/// (`work/runtime/rotate-overlimit.json` seats values;
/// `scripts/rotate-overlimit.mjs:266-285` baseEntry).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateOverlimitSeat {
    /// Seat role.
    pub role: String,
    /// Roster position.
    pub position: String,
    /// Bound native session id (explicit `null` when unbound).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub bound_native_id: Option<Option<String>>,
    /// Warn-threshold bytes at last measurement.
    #[serde(default)]
    pub threshold_bytes: i64,
    /// Require-tier bytes (110% of threshold).
    #[serde(default)]
    pub require_bytes: i64,
    /// Last measured storage bytes.
    #[serde(default)]
    pub last_measured_bytes: i64,
    /// Last measured ratio vs threshold.
    #[serde(default)]
    pub last_ratio: f64,
    /// Human-readable metric label.
    pub metric_label: String,
    /// Current tier (`advise`/`require`).
    pub tier: String,
    /// First busy-observation timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub observed_busy_at_ms: Option<Option<i64>>,
    /// Advise letter send timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub advise_sent_at_ms: Option<Option<i64>>,
    /// Require letter id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub require_letter_id: Option<Option<String>>,
    /// Require letter send timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub require_sent_at_ms: Option<Option<i64>>,
    /// Require letter delivery timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub require_delivered_at_ms: Option<Option<i64>>,
    /// Leader notification timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub leader_notified_at_ms: Option<Option<i64>>,
    /// Whether delivery hold is currently active.
    #[serde(default)]
    pub hold_active: bool,
    /// Whether this seat is exempt from holds.
    #[serde(default)]
    pub exempt_hold: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `work/runtime/rotate-overlimit.json` file (`{v, seats}`;
/// `scripts/rotate-overlimit.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateOverlimitFile {
    /// Schema version.
    pub v: u32,
    /// Per-role overlimit entries.
    #[serde(default)]
    pub seats: IndexMap<String, RotateOverlimitSeat>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Shared rotate action params for `rotate.prepare` / `rotate.exec` /
/// `rotate.complete` / `rotate.cancel` / `rotate.force` / `rotate.adopt`
/// (Stage 185 design surface; mirrors the CLI rotate verbs).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateActionParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Seat role to act on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Seat name to act on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Seat name carrier (portal shape).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Action verb (`prepare`/`exec`/`complete`/`cancel`/`force`/`adopt`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Rotate mode (`auto`/`force`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Structured target override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<RotateTarget>,
    /// Flat target engine carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_engine: Option<String>,
    /// Flat target model carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_model: Option<String>,
    /// Flat target effort carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_effort: Option<String>,
    /// Flat target profile carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_profile: Option<String>,
    /// Dry-run flag where supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    /// Optional `rotate.prepare` flag (C1459): when `true`, the core also
    /// dispatches the auto-mode write-instruction shout in the background and
    /// reports `shoutQueued` / `shoutBackground` in the result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shout: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One seat-runtime member (`work/runtime/seat-runtime.json` members values;
/// `scripts/seat-runtime.mjs` normalized scalars, each string-or-null).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatRuntimeMember {
    /// Thinking effort.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub effort: Option<Option<String>>,
    /// Engine model.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<Option<String>>,
    /// Native session id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub native_id: Option<Option<String>>,
    /// Runtime read timestamp.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_at: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `work/runtime/seat-runtime.json` file (`{members, updatedAt}`;
/// `scripts/seat-runtime.mjs:284` payload; `updatedAt` is an ISO string).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatRuntimeFile {
    /// Per-seat runtime snapshots keyed by member name.
    #[serde(default)]
    pub members: IndexMap<String, SeatRuntimeMember>,
    /// Last refresh timestamp (ISO string, explicit `null` pre-first-write).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One watchdog-surveyed roster member (`initializer/src/server.mjs`
/// `scanWatchdogRegistry` member rows plus enrichment fields).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogMemberItem {
    /// Roster role.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Option<String>>,
    /// Member name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// Engine id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Locked herdr terminal.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Native session id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub native_id: Option<Option<String>>,
    /// Roster status column.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<Option<String>>,
    /// Whether the terminal is live (explicit `null` when unknown).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub live: Option<Option<bool>>,
    /// Live herdr state (explicit `null` when unknown).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub state: Option<Option<String>>,
    /// Terminal lifecycle label.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub lifecycle: Option<Option<String>>,
    /// Session storage display label.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub storage_label: Option<Option<String>>,
    /// Unread inbox count.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub inbox_count: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One watchdog-registry project row (`initializer/src/server.mjs`
/// `scanWatchdogRegistry` / `decorateRegistryEntry` output).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogProjectItem {
    /// Project root directory.
    pub dir: String,
    /// Roster mode (`S`/`M`).
    pub mode: String,
    /// Whether this is a legacy S-mode project (`legacyModeS`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_mode_s: Option<bool>,
    /// Verifier placement mode.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub verifier_mode: Option<Option<String>>,
    /// Lineup summary (engine-defined object).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub lineup: Option<Option<Value>>,
    /// Registry health (`ok`/`paused`/`stopped`/`missing`/`error`).
    pub health: String,
    /// Watchdog ledger state (`wdState`).
    pub wd_state: String,
    /// Human-readable warning when health is not `ok`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub warning: Option<Option<String>>,
    /// Registry entry display time.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub time: Option<Option<String>>,
    /// Registry entry registration timestamp.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub registered_at: Option<Option<String>>,
    /// Registry entry last-update timestamp.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<Option<String>>,
    /// Surveyed roster members.
    #[serde(default)]
    pub members: Vec<WatchdogMemberItem>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `watchdog` registry result (`GET /api/watchdogs` projects list;
/// `initializer/src/server.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogRegistryResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Registry project rows.
    #[serde(default)]
    pub projects: Vec<WatchdogProjectItem>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One active watchdog alert row (`GET /api/alerts` alerts entries;
/// `initializer/src/server.mjs` `collectWatchdogAlerts`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogAlertItem {
    /// Project display name (or `system-prompts`).
    pub project: String,
    /// Project root (or prompt-file path for system alerts).
    pub dir: String,
    /// Project mode (`global` for system alerts).
    pub mode: String,
    /// Registry entry time.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub registered_at: Option<Option<String>>,
    /// Watchdog state at collection time.
    pub state: String,
    /// Ledger row time cell.
    pub time: String,
    /// Ledger row event cell.
    pub event: String,
    /// Ledger row detail cell.
    pub detail: String,
    /// Structured issues (system-prompt alerts only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues: Option<Vec<Value>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `watchdog.alerts` result (`GET /api/alerts`: `{ok, alerts, projects}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogAlertsResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Active alert rows.
    #[serde(default)]
    pub alerts: Vec<WatchdogAlertItem>,
    /// Registry projects consulted.
    #[serde(default)]
    pub projects: Vec<WatchdogProjectItem>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `watchdog.status` result (registry + alerts roll-up).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogStatusResult {
    /// Whether the status roll-up succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Aggregate watchdog state when reported.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub state: Option<Option<String>>,
    /// Registry project rows.
    #[serde(default)]
    pub projects: Vec<WatchdogProjectItem>,
    /// Active alert rows.
    #[serde(default)]
    pub alerts: Vec<WatchdogAlertItem>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `watchdog.tick` params (single-project tick trigger).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogTickParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `watchdog.start` params (`scripts/watchdog-start.mjs`: register project
/// in watchdog registry and optionally run initial tick).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogStartParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Skip the initial immediate tick (`WATCHDOG_START_NO_INITIAL_TICK=1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_initial_tick: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `watchdog.stop` params (`scripts/watchdog-stop.mjs`: unregister project
/// and mark `watchdog.md` ledgers `state: stopped`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogStopParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Result for `watchdog.start` / `watchdog.stop`
/// (`scripts/watchdog-start.mjs:34-52`, `scripts/watchdog-stop.mjs:27-62`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchdogLifecycleResult {
    /// Whether the operation succeeded.
    pub ok: bool,
    /// Resolved project directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Project mode (`M` or `S`, returned by `watchdog.start`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Whether the project was already registered (`watchdog.start`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existed: Option<bool>,
    /// Whether an entry was removed (`watchdog.stop`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<bool>,
    /// Remaining managed project count (`watchdog.stop`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    /// Registry timestamp (`watchdog.start`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// Whether the initial tick ran (`watchdog.start`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_tick_ran: Option<bool>,
    /// Human-readable summary line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.env` params (`scripts/seat-env.mjs:525-580`: `--project-root <dir>`
/// or `--all`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEnvParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Sync all active registered projects (`--all`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Per-project outcome returned by `seat.env`
/// (`scripts/seat-env.mjs:551-580`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEnvProjectResult {
    /// Whether syncing this project succeeded.
    pub ok: bool,
    /// Project root directory.
    pub root: String,
    /// Whether any seat-env entries changed.
    #[serde(default)]
    pub changed: bool,
    /// Number of seat-env entries processed.
    #[serde(default)]
    pub count: i64,
    /// Labels calibrated during sync (single-project sync).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels_updated: Vec<String>,
    /// Error message when `ok` is `false`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.env` result (`scripts/seat-env.mjs:551-580`, supports both
/// single-project and `--all` responses).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEnvResult {
    /// Overall success flag.
    pub ok: bool,
    /// Single-project outcome (when `all` is not set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<SeatEnvProjectResult>,
    /// Per-project outcomes (when `all` is `true`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<SeatEnvProjectResult>,
    /// Aggregate error text, when any.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.revive` params (`scripts/revive.mjs` CLI surface and the portal
/// `{workspaceId, name}` carrier).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReviveParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Portal workspace id carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Seat name to revive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Seat name alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Seat role alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.revive` result (`POST /_portal/api/seat/revive` body;
/// `initializer/src/server.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReviveResult {
    /// Whether the revive succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Portal workspace id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<Option<String>>,
    /// Seat name acted on.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// Seat name echo.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub seat: Option<Option<String>>,
    /// Child process exit code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Captured stdout.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stdout: Option<Option<String>>,
    /// Captured stderr.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stderr: Option<Option<String>>,
    /// Failure code.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<Option<String>>,
    /// Failure error text.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Owner record of the atomic revive directory lock
/// (`.revive-<role>.lock/owner.json`; `scripts/revive.mjs:544-548`:
/// `{pid, ts}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReviveLockOwner {
    /// Lock holder pid.
    pub pid: i64,
    /// Lock acquisition/renewal timestamp (ms).
    pub ts: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `decision.nextId` params (`scripts/decision.mjs` `allocateNextId`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DecisionNextIdParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Claiming owner identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `decision.append` params (`scripts/decision.mjs` `appendDecision`:
/// `{title, body, id?, date?, owner}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DecisionAppendParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Requested decision id (`D-###`), when pre-claimed.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<String>>,
    /// Decision title (single line).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<Option<String>>,
    /// Decision body markdown.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub body: Option<Option<String>>,
    /// Decision date (`YYYY-MM-DD`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub date: Option<Option<String>>,
    /// Writing owner identity.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `decision.amend` params (`scripts/decision.mjs` `amendDecision`:
/// `{id, body, owner}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DecisionAmendParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Target decision id (`D-###`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<String>>,
    /// Amendment body markdown.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub body: Option<Option<String>>,
    /// Writing owner identity.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Decision write result (`allocateNextId` returns `{id, num}`;
/// `amendDecision` returns `{id, insertedAt}`; `scripts/decision.mjs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DecisionWriteResult {
    /// Whether the write succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Decision id (`D-###`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<String>>,
    /// Numeric decision sequence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num: Option<i64>,
    /// Amendment insertion offset (amend only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inserted_at: Option<i64>,
    /// Writing owner identity.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Decision lock-file payload (`ledger/.decision-id.lock` JSON content;
/// `scripts/decision.mjs` `acquireDecisionLock`: `{pid, owner, ts,
/// createdAt}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DecisionLockFile {
    /// Lock holder pid.
    pub pid: i64,
    /// Lock holder owner identity.
    pub owner: String,
    /// Lock acquisition timestamp (ms).
    pub ts: i64,
    /// Lock acquisition timestamp (ISO string).
    pub created_at: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Decision claim-file payload (`ledger/.decision-claims/D-###.json`;
/// `scripts/decision.mjs` `writeClaimFile`: `{id, owner, createdAt}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DecisionClaimFile {
    /// Claimed decision id.
    pub id: String,
    /// Claiming owner identity.
    pub owner: String,
    /// Claim timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_task_enabled_defaults_to_true_and_respects_explicit_false() {
        let omitted: ScheduleTask = serde_json::from_value(serde_json::json!({
            "name": "daily-check",
            "to": "leader",
            "message": "ping",
            "trigger": { "kind": "daily", "hour": 9, "minute": 30 }
        }))
        .expect("deserialize omitted enabled");
        assert!(omitted.enabled, "omitted enabled must default to true (JS schedules.mjs parity)");

        let explicit_false: ScheduleTask = serde_json::from_value(serde_json::json!({
            "name": "daily-paused",
            "to": "leader",
            "message": "ping",
            "trigger": { "kind": "daily", "hour": 9, "minute": 30 },
            "enabled": false
        }))
        .expect("deserialize explicit false");
        assert!(!explicit_false.enabled, "explicit enabled: false must remain false");
    }
}
