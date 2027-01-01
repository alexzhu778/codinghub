//! Scheduled-task engine — faithful port of `core/l2/schedules.mjs`
//! (802 lines).
//!
//! Invariants carried over verbatim from the JS engine:
//! - Store at `work/runtime/schedules.json`, written atomically via a
//!   same-directory tmp file, `0600`, rename (plus final `chmod 0600`).
//! - Reading the store is fail-safe: missing / corrupt / non-object
//!   payloads read as an empty task list; non-object task entries are
//!   filtered out (JS `readStore`).
//! - Trigger math (`daily` / `weekly` / `monthly`) is in the *local*
//!   timezone (JS `new Date(y, m, d, h, mi)`), never UTC; `monthly`
//!   clamps the day to the month length (Feb 31 -> Feb 28/29, Dec -> Jan
//!   rollover included); overflow dates in `once_at` are rejected.
//! - Write guard: the JS module's inline test-mode guard
//!   (`schedulesIsTestMode`: only `CODINGHUB_TEST=1` counts — no
//!   `NODE_TEST_CONTEXT`, no guard-disable) refuses store writes inside
//!   real registered projects.
//! - `runScheduleNow` never changes the enabled state except the
//!   auto-disable on delivery errors that carry
//!   `disableSchedule === true` or `code === 'RECIPIENT_NOT_IN_ROSTER'`
//!   (which is also persisted: `lastStatus=error`, `lastError`, and the
//!   task is disabled with `nextRunAt=null`).
//! - `tickProjectSchedules`: a concurrency guard returns
//!   `skippedBusy` instead of double-firing; after downtime spanning
//!   many days a due task fires exactly once because its next run is
//!   recomputed from `now` (no catch-up replay); one-shot tasks complete
//!   (`enabled=false`, `completedAt=now`) on tick, recurring tasks roll
//!   to their next slot. Delivery never happens under the store lock;
//!   the merge step re-reads the latest on-disk task and only folds
//!   runtime fields back — a task deleted mid-delivery is never
//!   resurrected. Before enqueueing, the tick persists a `firing`
//!   claim for the task (C1480 §4): claim/bookkeeping write failures
//!   are reported in `errors`, never swallowed, and a claimed task
//!   is never due again — at-most-once delivery. The claim records
//!   the owning process (`pid` + per-process `ownerToken`) and a
//!   pre-generated `mailId`/`idempotencyKey` (C1490 §III); a later
//!   tick recovers foreign claims by mailbox lookup (found → book
//!   ok, missing → `missed`, never resent) so a crash can never
//!   wedge a task in `firing` forever.
//! - Mail body is exactly
//!   `[from: scheduler] [SCHEDULE <id> · <name>] <message>`.
//!
//! The engine core works on `serde_json::Value` task objects (the JS
//! object shape, extra fields preserved verbatim); typed RPC wrappers
//! convert through `codinghub_rpc_types::lifecycle::Schedule*`.

use crate::error::{invalid_params, not_found};
use codinghub_project::test_guard;
use crate::traits::{
    MailSendError, atomic_write_0600, js_len, js_to_string, millis_to_iso, random_hex,
    resolve_absolute,
};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use codinghub_rpc_types::{ScheduleTask, ScheduleTrigger};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// JS `SCHEDULE_TRIGGER_KINDS`.
pub const SCHEDULE_TRIGGER_KINDS: &[&str] =
    &["once_at", "once_delay", "daily", "weekly", "monthly"];

// ---------------------------------------------------------------------------
// Test-mode write guard (JS inline schedulesIsTestMode / assertWritableRoot)
// ---------------------------------------------------------------------------

/// Unified with `codinghub_project::test_guard::is_isolated_runtime`.
pub fn schedules_is_test_mode(env: Option<&HashMap<String, String>>) -> bool {
    test_guard::is_isolated_runtime(env)
}

/// Unified with `codinghub_project::test_guard::assert_writable_root`.
pub fn assert_writable_root(
    root_or_path: &Path,
    op: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<(), codinghub_rpc_types::CoreRpcError> {
    test_guard::assert_writable_root(root_or_path, op, env)
}

// ---------------------------------------------------------------------------
// Paths, store IO, per-root lock, tick reentrancy guard
// ---------------------------------------------------------------------------

/// JS `schedulesFilePath(projectRoot)`.
pub fn schedules_file_path(project_root: &Path) -> PathBuf {
    resolve_absolute(project_root)
        .join("work")
        .join("runtime")
        .join("schedules.json")
}

fn is_plain_object(value: &Value) -> bool {
    matches!(value, Value::Object(_))
}

/// JS `readStore`: fail-safe `{version:1, tasks:[plain objects]}`.
fn read_store(project_root: &Path) -> Vec<Value> {
    let file = schedules_file_path(project_root);
    let Ok(raw) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(obj) = parsed.as_object() else {
        return Vec::new();
    };
    let Some(tasks) = obj.get("tasks").and_then(|t| t.as_array()) else {
        return Vec::new();
    };
    tasks.iter().filter(|t| is_plain_object(t)).cloned().collect()
}

/// JS `writeStore`: guard + atomic `0600` write of `{version:1, tasks}`.
fn write_store(project_root: &Path, tasks: &[Value]) -> Result<(), codinghub_rpc_types::CoreRpcError> {
    assert_writable_root(project_root, "schedules.writeStore", None)?;
    let file = schedules_file_path(project_root);
    let payload = Value::Object(Map::from_iter([
        ("version".to_string(), Value::from(1)),
        (
            "tasks".to_string(),
            Value::Array(tasks.to_vec()),
        ),
    ]));
    let json = serde_json::to_string_pretty(&payload)
        .map_err(|e| crate::error::internal(format!("failed to serialize schedules store: {e}")))?;
    atomic_write_0600(&file, &format!("{json}\n"))
}

static STORE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn store_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    STORE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The per-project-root store lock (JS `projectStoreLocks` map keyed by
/// the resolved root).
pub fn project_store_lock(project_root: &Path) -> Arc<Mutex<()>> {
    let key = resolve_absolute(project_root);
    let mut map = store_locks().lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// JS `withProjectStoreLock(projectRoot, fn)` (sync form): runs `f`
/// under the per-root lock. Lock poisoning is recovered, not fatal.
pub fn with_project_store_lock<R>(project_root: &Path, f: impl FnOnce() -> R) -> R {
    let lock = project_store_lock(project_root);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

static ACTIVE_TICKS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn active_ticks() -> &'static Mutex<HashSet<PathBuf>> {
    ACTIVE_TICKS.get_or_init(|| Mutex::new(HashSet::new()))
}

// ---------------------------------------------------------------------------
// Value helpers
// ---------------------------------------------------------------------------

fn obj_get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|o| o.get(key))
}

fn set_field(task: &mut Value, key: &str, value: Value) {
    if let Some(obj) = task.as_object_mut() {
        obj.insert(key.to_string(), value);
    }
}

fn string_field(task: &Value, key: &str) -> Option<String> {
    obj_get(task, key).and_then(|v| v.as_str().map(str::to_string))
}

/// Display a stored field the way JS template literals would
/// (`undefined` for a missing key).
fn field_display(task: &Value, key: &str) -> String {
    match obj_get(task, key) {
        None => "undefined".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => js_to_string(other),
    }
}

/// Key-order-insensitive JSON rendering for trigger-equality checks.
fn canonical_json(value: &Value) -> String {
    fn canon(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let mut sorted: Vec<(&String, &Value)> = map.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(b.0));
                Value::Object(
                    sorted
                        .into_iter()
                        .map(|(k, val)| (k.clone(), canon(val)))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(canon).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&canon(value)).unwrap_or_default()
}

/// JS `Number.isInteger` on a JSON number value.
fn value_as_int(value: &Value) -> Option<i64> {
    let n = value.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        Some(f as i64)
    } else {
        None
    }
}

fn require_int(value: Option<&Value>, field: &str, min: i64, max: i64) -> Result<i64, codinghub_rpc_types::CoreRpcError> {
    let checked = value.and_then(value_as_int);
    match checked {
        Some(v) if (min..=max).contains(&v) => Ok(v),
        _ => Err(invalid_params(format!("{field} 必须是 {min}..{max} 的整数"))),
    }
}

/// JS `normalizeId(raw, field='id')`.
fn normalize_id(raw: Option<&Value>, field: &str) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    match raw {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_string()),
        Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite()) => {
            Ok(js_to_string(&Value::Number(n.clone())))
        }
        Some(_) => Err(invalid_params(format!("{field} 必须是非空字符串"))),
    }
}

/// JS `runCountOf(task)`.
fn run_count_of(task: &Value) -> i64 {
    match obj_get(task, "runCount") {
        Some(v) => match crate::traits::js_to_number(v) {
            Some(f) if f.is_finite() && f >= 0.0 => f.floor() as i64,
            _ => 0,
        },
        None => 0,
    }
}

// ---------------------------------------------------------------------------
// Local-time parsing and trigger math
// ---------------------------------------------------------------------------

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let this = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or_default();
    let next = NaiveDate::from_ymd_opt(next_year, next_month, 1).unwrap_or_default();
    (next - this).num_days().max(0) as u32
}

fn digits(bytes: &[u8], start: usize, len: usize) -> Option<i64> {
    if start + len > bytes.len() {
        return None;
    }
    let slice = &bytes[start..start + len];
    if !slice.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(slice).ok()?.parse().ok()
}

/// JS `parseLocalOrIsoDate(raw)` -> epoch millis. Accepts exactly the JS
/// regex shape `YYYY-MM-DD([T ]HH:MM[:SS[.fraction]])?(Z|[+-]HH:MM|[+-]HHMM)?`
/// with range/overflow validation; naive forms are local time.
pub fn parse_local_or_iso_date(raw: &str) -> Result<i64, codinghub_rpc_types::CoreRpcError> {
    let invalid = || invalid_params(format!("非法的时间格式：{}", raw.trim()));
    if raw.trim().is_empty() {
        return Err(invalid_params("时间字符串必须是非空字符串"));
    }
    let strim = raw.trim();
    let bytes = strim.as_bytes();
    if bytes.len() < 10 {
        return Err(invalid());
    }
    let year = digits(bytes, 0, 4).ok_or_else(invalid)? as i32;
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return Err(invalid());
    }
    let month = digits(bytes, 5, 2).ok_or_else(invalid)? as u32;
    let day = digits(bytes, 8, 2).ok_or_else(invalid)?;
    if !(1..=12).contains(&month) {
        return Err(invalid());
    }
    let dim = i64::from(days_in_month(year, month));
    if day < 1 || day > dim {
        return Err(invalid());
    }
    let mut rest = &strim[10..];
    // Time zone suffix (validated later); naive otherwise.
    let mut tz_offset_minutes: Option<i64> = None;
    if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        tz_offset_minutes = Some(0);
        rest = stripped;
    } else if rest.len() >= 6 {
        let tail = &rest[rest.len() - 6..];
        let tb = tail.as_bytes();
        if (tb[0] == b'+' || tb[0] == b'-')
            && tb.get(3) == Some(&b':')
            && digits(tb, 1, 2).is_some()
            && digits(tb, 4, 2).is_some()
        {
            let sign = if tb[0] == b'-' { -1 } else { 1 };
            let oh = digits(tb, 1, 2).expect("checked");
            let om = digits(tb, 4, 2).expect("checked");
            if oh > 23 || om > 59 {
                return Err(invalid());
            }
            tz_offset_minutes = Some(sign * (oh * 60 + om));
            rest = &rest[..rest.len() - 6];
        }
    }
    if tz_offset_minutes.is_none() && rest.len() >= 5 {
        let tail = &rest[rest.len() - 5..];
        let tb = tail.as_bytes();
        if (tb[0] == b'+' || tb[0] == b'-')
            && digits(tb, 1, 2).is_some()
            && digits(tb, 3, 2).is_some()
        {
            // Only a suffix when what precedes it is a complete date/time
            // shape (possibly bare date). The date part is fixed-width, so
            // a 5-char tail here can only attach at position >= 10.
            let sign = if tb[0] == b'-' { -1 } else { 1 };
            let oh = digits(tb, 1, 2).expect("checked");
            let om = digits(tb, 3, 2).expect("checked");
            if oh > 23 || om > 59 {
                return Err(invalid());
            }
            tz_offset_minutes = Some(sign * (oh * 60 + om));
            rest = &rest[..rest.len() - 5];
        }
    }
    let (hour, minute, second, millisecond) = if rest.is_empty() {
        (0, 0, 0, 0)
    } else {
        let sep = rest.as_bytes()[0];
        if sep != b'T' && sep != b' ' {
            return Err(invalid());
        }
        let time = &rest[1..];
        let tb = time.as_bytes();
        if tb.len() < 5 || tb.get(2) != Some(&b':') {
            return Err(invalid());
        }
        let hh = digits(tb, 0, 2).ok_or_else(invalid)?;
        let mm = digits(tb, 3, 2).ok_or_else(invalid)?;
        let mut idx = 5usize;
        let (mut ss, mut ms) = (0i64, 0i64);
        if tb.get(idx) == Some(&b':') {
            ss = digits(tb, idx + 1, 2).ok_or_else(invalid)?;
            idx += 3;
            if tb.get(idx) == Some(&b'.') {
                idx += 1;
                let start = idx;
                while tb.get(idx).is_some_and(|b| b.is_ascii_digit()) {
                    idx += 1;
                }
                if idx == start {
                    return Err(invalid());
                }
                let frac = &time[start..idx];
                let first3: String = frac.chars().take(3).collect();
                let padded = format!("{first3:0<3}");
                ms = padded.parse().map_err(|_| invalid())?;
            }
        }
        if idx != tb.len() {
            return Err(invalid());
        }
        (hh, mm, ss, ms)
    };
    if hour > 23 || minute > 59 || second > 59 {
        return Err(invalid());
    }
    let date = NaiveDate::from_ymd_opt(year, month, day as u32).ok_or_else(invalid)?;
    let naive_ms = date
        .and_hms_milli_opt(hour as u32, minute as u32, second as u32, millisecond as u32)
        .ok_or_else(invalid)?;
    match tz_offset_minutes {
        Some(offset) => Ok(naive_ms.and_utc().timestamp_millis() - offset * 60_000),
        None => {
            let local = Local.from_local_datetime(&naive_ms);
            let dt = match local {
                chrono::LocalResult::Single(dt) => dt,
                chrono::LocalResult::Ambiguous(earliest, _) => earliest,
                chrono::LocalResult::None => return Err(invalid()),
            };
            // JS re-checks the components round-trip (DST-gap shifts fail).
            if dt.year() != year
                || dt.month() != month
                || dt.day() != day as u32
                || dt.hour() != hour as u32
                || dt.minute() != minute as u32
                || dt.second() != second as u32
            {
                return Err(invalid());
            }
            Ok(dt.timestamp_millis())
        }
    }
}

/// Build a local candidate datetime the way JS `new Date(y, m, d, h, mi)`
/// does (day overflow rolls into following months; DST gaps roll
/// forward). `day` is 1-based and may overflow the month.
fn local_candidate(year: i32, month: u32, day: i64, hour: i64, minute: i64) -> Option<DateTime<Local>> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let date = first + chrono::Duration::days((day - 1).max(0));
    let naive = date.and_hms_opt(hour as u32, minute as u32, 0)?;
    local_from_naive(naive)
}

fn local_from_naive(naive: NaiveDateTime) -> Option<DateTime<Local>> {
    let mut current = naive;
    for _ in 0..4 {
        match Local.from_local_datetime(&current) {
            chrono::LocalResult::Single(dt) => return Some(dt),
            chrono::LocalResult::Ambiguous(earliest, _) => return Some(earliest),
            chrono::LocalResult::None => {
                current += chrono::Duration::hours(1);
            }
        }
    }
    None
}

fn valid_hm(hour: Option<i64>, minute: Option<i64>) -> Option<(i64, i64)> {
    match (hour, minute) {
        (Some(h), Some(m)) if (0..=23).contains(&h) && (0..=59).contains(&m) => Some((h, m)),
        _ => None,
    }
}

/// JS `computeNextRunAt(trigger, afterMs)` on the raw JSON trigger:
/// ISO string or `None` (JS `null`). `once_delay` always yields `None`.
pub fn compute_next_run_at_value(trigger: &Value, after_ms: i64) -> Option<String> {
    let kind = obj_get(trigger, "kind").and_then(|v| v.as_str())?;
    let after_dt = Utc.timestamp_millis_opt(after_ms).single()?;
    let to_iso = |dt: DateTime<Local>| millis_to_iso(dt.timestamp_millis());
    match kind {
        "once_at" => {
            let run_at = obj_get(trigger, "runAt").and_then(|v| v.as_str())?;
            let ts = parse_local_or_iso_date(run_at).ok()?;
            if ts > after_ms {
                Some(millis_to_iso(ts))
            } else {
                None
            }
        }
        "once_delay" => None,
        "daily" => {
            let (hour, minute) = valid_hm(
                obj_get(trigger, "hour").and_then(value_as_int),
                obj_get(trigger, "minute").and_then(value_as_int),
            )?;
            let base = after_dt.with_timezone(&Local);
            let today = local_candidate(base.year(), base.month(), i64::from(base.day()), hour, minute)?;
            if today.timestamp_millis() > after_ms {
                Some(to_iso(today))
            } else {
                let tomorrow = local_candidate(
                    base.year(),
                    base.month(),
                    i64::from(base.day()) + 1,
                    hour,
                    minute,
                )?;
                Some(to_iso(tomorrow))
            }
        }
        "weekly" => {
            let weekdays_raw = obj_get(trigger, "weekdays")?.as_array()?;
            if weekdays_raw.is_empty() {
                return None;
            }
            let mut wanted: HashSet<i64> = HashSet::new();
            for d in weekdays_raw {
                let v = value_as_int(d).filter(|x| (0..=6).contains(x))?;
                wanted.insert(v);
            }
            let (hour, minute) = valid_hm(
                obj_get(trigger, "hour").and_then(value_as_int),
                obj_get(trigger, "minute").and_then(value_as_int),
            )?;
            let base = after_dt.with_timezone(&Local);
            for offset in 0..=7i64 {
                let candidate = local_candidate(
                    base.year(),
                    base.month(),
                    i64::from(base.day()) + offset,
                    hour,
                    minute,
                )?;
                let weekday = i64::from(candidate.weekday().num_days_from_sunday());
                if wanted.contains(&weekday) && candidate.timestamp_millis() > after_ms {
                    return Some(to_iso(candidate));
                }
            }
            None
        }
        "monthly" => {
            let day_of_month = obj_get(trigger, "dayOfMonth").and_then(value_as_int)?;
            if !(1..=31).contains(&day_of_month) {
                return None;
            }
            let (hour, minute) = valid_hm(
                obj_get(trigger, "hour").and_then(value_as_int),
                obj_get(trigger, "minute").and_then(value_as_int),
            )?;
            let base = after_dt.with_timezone(&Local);
            // Month arithmetic with year rollover (JS Date(y, m+offset, 1)).
            let start_index = i64::from(base.year()) * 12 + i64::from(base.month()) - 1;
            for offset in 0..24i64 {
                let idx = start_index + offset;
                let y = idx.div_euclid(12) as i32;
                let m = (idx.rem_euclid(12) + 1) as u32;
                let clamped = day_of_month.min(i64::from(days_in_month(y, m)));
                let candidate = local_candidate(y, m, clamped, hour, minute)?;
                if candidate.timestamp_millis() > after_ms {
                    return Some(to_iso(candidate));
                }
            }
            None
        }
        _ => None,
    }
}

/// Typed JS `computeNextRunAt(trigger, afterMs)`.
pub fn compute_next_run_at(trigger: &ScheduleTrigger, after_ms: i64) -> Option<String> {
    let value = serde_json::to_value(trigger).ok()?;
    compute_next_run_at_value(&value, after_ms)
}

fn optional_hours_minutes_delay(raw: &Map<String, Value>) -> Result<Option<i64>, codinghub_rpc_types::CoreRpcError> {
    let hours_v = raw.get("hours").filter(|v| !v.is_null());
    let minutes_v = raw.get("minutes").filter(|v| !v.is_null());
    if hours_v.is_none() && minutes_v.is_none() {
        return Ok(None);
    }
    let hours = match hours_v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(_) => None,
        None => Some(0.0),
    };
    let minutes = match minutes_v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(_) => None,
        None => Some(0.0),
    };
    let (Some(h), Some(m)) = (hours, minutes) else {
        return Err(invalid_params("once_delay 的 hours/minutes 必须是数字"));
    };
    let total = h.floor() as i64 * 60 + m.floor() as i64;
    if !(1..=525_600).contains(&total) {
        return Err(invalid_params("once_delay 的总时长必须是 1..525600 分钟内的整数"));
    }
    Ok(Some(total))
}

/// JS `validateAndNormalizeTrigger(raw, nowMs)` on the raw JSON trigger.
/// Returns `(normalized_trigger, next_run_at)`.
pub fn validate_and_normalize_trigger_value(
    raw: &Value,
    now_ms: i64,
) -> Result<(Value, Option<String>), codinghub_rpc_types::CoreRpcError> {
    let Some(raw_obj) = raw.as_object() else {
        return Err(invalid_params("trigger 必须是对象"));
    };
    let kind = raw_obj
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if !SCHEDULE_TRIGGER_KINDS.contains(&kind) {
        return Err(invalid_params(format!(
            "trigger.kind 必须是以下之一：{}",
            SCHEDULE_TRIGGER_KINDS.join("|")
        )));
    }
    match kind {
        "once_at" => {
            let run_at_raw = raw_obj.get("runAt").and_then(|v| v.as_str()).unwrap_or("");
            if run_at_raw.trim().is_empty() {
                return Err(invalid_params("once_at 需要非空 runAt"));
            }
            let ts = parse_local_or_iso_date(run_at_raw)?;
            let iso = millis_to_iso(ts);
            let trigger = Value::Object(Map::from_iter([
                ("kind".to_string(), Value::from("once_at")),
                ("runAt".to_string(), Value::from(iso.clone())),
            ]));
            Ok((trigger, if ts > now_ms { Some(iso) } else { None }))
        }
        "once_delay" => {
            let delay_minutes = match raw_obj.get("delayMinutes").filter(|v| !v.is_null()) {
                Some(v) => match value_as_int(v) {
                    Some(d) if (1..=525_600).contains(&d) => d,
                    _ => {
                        return Err(invalid_params(
                            "once_delay.delayMinutes 必须是 1..525600 的正整数",
                        ))
                    }
                },
                None => optional_hours_minutes_delay(raw_obj)?.ok_or_else(|| {
                    invalid_params("once_delay 需要 delayMinutes 或 hours/minutes")
                })?,
            };
            let trigger = Value::Object(Map::from_iter([
                ("kind".to_string(), Value::from("once_delay")),
                ("delayMinutes".to_string(), Value::from(delay_minutes)),
            ]));
            Ok((
                trigger,
                Some(millis_to_iso(now_ms + delay_minutes * 60_000)),
            ))
        }
        "daily" => {
            let hour = require_int(raw_obj.get("hour"), "daily.hour", 0, 23)?;
            let minute = require_int(raw_obj.get("minute"), "daily.minute", 0, 59)?;
            let trigger = Value::Object(Map::from_iter([
                ("kind".to_string(), Value::from("daily")),
                ("hour".to_string(), Value::from(hour)),
                ("minute".to_string(), Value::from(minute)),
            ]));
            let next = compute_next_run_at_value(&trigger, now_ms);
            Ok((trigger, next))
        }
        "weekly" => {
            let weekdays_raw = raw_obj
                .get("weekdays")
                .and_then(|v| v.as_array())
                .filter(|a| !a.is_empty())
                .ok_or_else(|| invalid_params("weekly.weekdays 必须是非空数组"))?;
            let mut weekdays: Vec<i64> = Vec::new();
            for day in weekdays_raw {
                match value_as_int(day) {
                    Some(d) if (0..=6).contains(&d) => weekdays.push(d),
                    _ => {
                        return Err(invalid_params(
                            "weekly.weekdays 每项必须是 0..6 的整数",
                        ))
                    }
                }
            }
            weekdays.sort_unstable();
            weekdays.dedup();
            let hour = require_int(raw_obj.get("hour"), "weekly.hour", 0, 23)?;
            let minute = require_int(raw_obj.get("minute"), "weekly.minute", 0, 59)?;
            let trigger = Value::Object(Map::from_iter([
                ("kind".to_string(), Value::from("weekly")),
                (
                    "weekdays".to_string(),
                    Value::Array(weekdays.into_iter().map(Value::from).collect()),
                ),
                ("hour".to_string(), Value::from(hour)),
                ("minute".to_string(), Value::from(minute)),
            ]));
            let next = compute_next_run_at_value(&trigger, now_ms);
            Ok((trigger, next))
        }
        _ => {
            // monthly
            let day_of_month = require_int(raw_obj.get("dayOfMonth"), "monthly.dayOfMonth", 1, 31)?;
            let hour = require_int(raw_obj.get("hour"), "monthly.hour", 0, 23)?;
            let minute = require_int(raw_obj.get("minute"), "monthly.minute", 0, 59)?;
            let trigger = Value::Object(Map::from_iter([
                ("kind".to_string(), Value::from("monthly")),
                ("dayOfMonth".to_string(), Value::from(day_of_month)),
                ("hour".to_string(), Value::from(hour)),
                ("minute".to_string(), Value::from(minute)),
            ]));
            let next = compute_next_run_at_value(&trigger, now_ms);
            Ok((trigger, next))
        }
    }
}

/// Normalized trigger result (typed form of JS
/// `validateAndNormalizeTrigger`'s `{trigger, nextRunAt}`).
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedTrigger {
    /// Normalized trigger in the exact JS field shape.
    pub trigger: ScheduleTrigger,
    /// Next run ISO timestamp, when computable.
    pub next_run_at: Option<String>,
}

/// Typed JS `validateAndNormalizeTrigger(trigger, nowMs)`.
pub fn validate_and_normalize_trigger(
    trigger: &ScheduleTrigger,
    now_ms: i64,
) -> Result<NormalizedTrigger, codinghub_rpc_types::CoreRpcError> {
    let value = serde_json::to_value(trigger)
        .map_err(|e| invalid_params(format!("trigger 必须是对象：{e}")))?;
    let (normalized, next_run_at) = validate_and_normalize_trigger_value(&value, now_ms)?;
    let typed: ScheduleTrigger = serde_json::from_value(normalized.clone()).unwrap_or_else(|_| {
        match normalized.as_object() {
            Some(map) => ScheduleTrigger::Other(map.clone().into_iter().collect()),
            None => ScheduleTrigger::default(),
        }
    });
    Ok(NormalizedTrigger {
        trigger: typed,
        next_run_at,
    })
}

// ---------------------------------------------------------------------------
// Field validation (JS validateName / validateRecipient / validateMessage)
// ---------------------------------------------------------------------------

fn validate_name(raw: Option<&Value>) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let Some(Value::String(s)) = raw else {
        return Err(invalid_params("name 必须是非空字符串"));
    };
    let name = s.trim();
    if js_len(name) < 1 || js_len(name) > 80 {
        return Err(invalid_params("name 去首尾空白后长度必须为 1..80 字符"));
    }
    Ok(name.to_string())
}

fn validate_recipient(
    raw: Option<&Value>,
    allowed_recipients: Option<&[String]>,
) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let Some(Value::String(s)) = raw.filter(|v| matches!(v, Value::String(_))) else {
        return Err(invalid_params("to 必须是非空字符串"));
    };
    let to = s.trim();
    if to.is_empty() {
        return Err(invalid_params("to 必须是非空字符串"));
    }
    if to == "human" {
        return Err(invalid_params("计划任务收件人不能是 human"));
    }
    if let Some(allowed) = allowed_recipients
        && !allowed.iter().any(|a| a == to)
    {
        return Err(invalid_params(format!("收件人不在允许列表内：{to}")));
    }
    Ok(to.to_string())
}

fn validate_message(raw: Option<&Value>) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let Some(Value::String(s)) = raw else {
        return Err(invalid_params("message 必须是非空字符串"));
    };
    let message = s.trim();
    if js_len(message) < 1 || js_len(message) > 4000 {
        return Err(invalid_params("message 去首尾空白后长度必须为 1..4000 字符"));
    }
    Ok(message.to_string())
}

/// Parse a stored `nextRunAt` the way JS `Date.parse` does (ISO strings
/// the engine itself wrote).
fn parse_stored_next_ms(value: Option<&Value>) -> Option<i64> {
    let s = value.and_then(|v| v.as_str())?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(s.trim()) {
        return Some(dt.timestamp_millis());
    }
    parse_local_or_iso_date(s).ok()
}

/// JS `formatScheduleMailBody(task)` (raw JSON task form).
pub fn format_schedule_mail_body_value(task: &Value) -> String {
    format!(
        "[from: scheduler] [SCHEDULE {} · {}] {}",
        field_display(task, "id"),
        field_display(task, "name"),
        field_display(task, "message")
    )
}

/// JS `formatScheduleMailBody(task)` (typed form).
pub fn format_schedule_mail_body(task: &ScheduleTask) -> String {
    format!(
        "[from: scheduler] [SCHEDULE {} · {}] {}",
        task.id, task.name, task.message
    )
}

// ---------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------

/// JS `listSchedules` result.
#[derive(Debug, Clone)]
pub struct ListOutcome {
    /// Resolved project root.
    pub project_root: PathBuf,
    /// All stored tasks (raw JSON objects).
    pub tasks: Vec<Value>,
}

/// JS `upsertSchedule` result.
#[derive(Debug, Clone)]
pub struct UpsertOutcome {
    /// The upserted task.
    pub task: Value,
    /// All tasks after the upsert.
    pub tasks: Vec<Value>,
}

/// JS `deleteSchedule` result.
#[derive(Debug, Clone)]
pub struct DeleteOutcome {
    /// Always `true` on success.
    pub deleted: bool,
    /// Deleted task id.
    pub id: String,
    /// Remaining tasks.
    pub tasks: Vec<Value>,
}

/// JS `toggleSchedule` result.
#[derive(Debug, Clone)]
pub struct ToggleOutcome {
    /// The toggled task.
    pub task: Value,
    /// All tasks after the toggle.
    pub tasks: Vec<Value>,
}

/// Options for [`upsert_schedule`] (JS `{allowedRecipients, nowMs}`).
#[derive(Debug, Clone, Copy)]
pub struct UpsertOptions<'a> {
    /// Roster recipient allow-list (`None` = no roster restriction).
    pub allowed_recipients: Option<&'a [String]>,
    /// Effective "now" in epoch millis (JS `nowMs`).
    pub now_ms: i64,
}

/// Options for [`toggle_schedule`] (JS `{nowMs, allowedRecipients}`).
#[derive(Debug, Clone, Copy)]
pub struct ToggleOptions<'a> {
    /// Effective "now" in epoch millis.
    pub now_ms: i64,
    /// Roster recipient allow-list (`None` = no roster restriction).
    pub allowed_recipients: Option<&'a [String]>,
}

// ---------------------------------------------------------------------------
// CRUD engine (JS listSchedules / upsertSchedule / deleteSchedule / toggleSchedule)
// ---------------------------------------------------------------------------

/// JS `listSchedules(projectRoot)`.
pub fn list_schedules(project_root: &Path) -> ListOutcome {
    let root_abs = resolve_absolute(project_root);
    let tasks = with_project_store_lock(&root_abs, || read_store(&root_abs));
    ListOutcome {
        project_root: root_abs,
        tasks,
    }
}

/// JS `listSchedulesAsync` (sync form; the store lock is taken inside).
pub fn list_schedules_async(project_root: &Path) -> ListOutcome {
    list_schedules(project_root)
}

fn upsert_schedule_unlocked(
    root_abs: &Path,
    input: &Value,
    opts: &UpsertOptions<'_>,
) -> Result<UpsertOutcome, codinghub_rpc_types::CoreRpcError> {
    let Some(input_obj) = input.as_object() else {
        return Err(invalid_params("task 必须是对象"));
    };
    let effective_now = opts.now_ms;
    let updated_at = millis_to_iso(effective_now);
    let name = validate_name(input_obj.get("name"))?;
    let to = validate_recipient(input_obj.get("to"), opts.allowed_recipients)?;
    let message = validate_message(input_obj.get("message"))?;
    let enabled = match input_obj.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid_params("enabled 必须是布尔值")),
    };
    let (trigger, normalized_next) = validate_and_normalize_trigger_value(
        input_obj.get("trigger").unwrap_or(&Value::Null),
        effective_now,
    )?;
    let trigger_kind = obj_get(&trigger, "kind")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let id = normalize_id(input_obj.get("id"), "id")?;
    let mut tasks = read_store(root_abs);

    if !id.is_empty() {
        let index = tasks
            .iter()
            .position(|t| string_field(t, "id").as_deref() == Some(id.as_str()))
            .ok_or_else(|| not_found(format!("未找到计划任务：{id}")))?;
        let existing = tasks[index].clone();
        let trigger_changed = canonical_json(obj_get(&existing, "trigger").unwrap_or(&Value::Null))
            != canonical_json(&trigger);
        let existing_enabled = matches!(obj_get(&existing, "enabled"), Some(Value::Bool(true)));
        let mut next_run_at: Value = Value::Null;
        let mut completed_at: Value = obj_get(&existing, "completedAt").cloned().unwrap_or(Value::Null);
        if enabled {
            if trigger_kind == "once_at" {
                let run_at = obj_get(&trigger, "runAt").and_then(|v| v.as_str()).unwrap_or_default();
                let ts = parse_local_or_iso_date(run_at)?;
                if ts <= effective_now {
                    return Err(invalid_params("单次定时时间必须在未来"));
                }
                next_run_at = Value::from(millis_to_iso(ts));
                completed_at = Value::Null;
            } else if trigger_kind == "once_delay" {
                completed_at = Value::Null;
                let delay_minutes = obj_get(&trigger, "delayMinutes")
                    .and_then(value_as_int)
                    .unwrap_or(0);
                if trigger_changed || !existing_enabled {
                    next_run_at = Value::from(millis_to_iso(
                        effective_now + delay_minutes * 60_000,
                    ));
                } else if let Some(existing_next) = string_field(&existing, "nextRunAt")
                    .filter(|s| !s.is_empty())
                {
                    next_run_at = Value::from(existing_next);
                } else {
                    next_run_at = Value::from(millis_to_iso(
                        effective_now + delay_minutes * 60_000,
                    ));
                }
            } else if trigger_changed || !existing_enabled {
                next_run_at = compute_next_run_at_value(&trigger, effective_now)
                    .map(Value::from)
                    .unwrap_or(Value::Null);
                completed_at = Value::Null;
            } else if let Some(existing_next) =
                string_field(&existing, "nextRunAt").filter(|s| !s.is_empty())
            {
                next_run_at = Value::from(existing_next);
            } else {
                next_run_at = normalized_next.map(Value::from).unwrap_or(Value::Null);
            }
        }
        let existing_created = string_field(&existing, "createdAt").unwrap_or_else(|| updated_at.clone());
        let mut task = existing.clone();
        set_field(&mut task, "id", Value::from(string_field(&existing, "id").unwrap_or_default()));
        set_field(&mut task, "name", Value::from(name));
        set_field(&mut task, "to", Value::from(to));
        set_field(&mut task, "message", Value::from(message));
        set_field(&mut task, "trigger", trigger);
        set_field(&mut task, "enabled", Value::from(enabled));
        set_field(&mut task, "nextRunAt", next_run_at);
        set_field(&mut task, "createdAt", Value::from(existing_created));
        set_field(&mut task, "updatedAt", Value::from(updated_at));
        set_field(&mut task, "runCount", Value::from(run_count_of(&existing)));
        set_field(
            &mut task,
            "lastRunAt",
            obj_get(&existing, "lastRunAt").cloned().unwrap_or(Value::Null),
        );
        set_field(
            &mut task,
            "lastStatus",
            obj_get(&existing, "lastStatus").cloned().unwrap_or(Value::Null),
        );
        set_field(
            &mut task,
            "lastMailId",
            obj_get(&existing, "lastMailId").cloned().unwrap_or(Value::Null),
        );
        set_field(
            &mut task,
            "lastError",
            obj_get(&existing, "lastError").cloned().unwrap_or(Value::Null),
        );
        set_field(&mut task, "completedAt", completed_at);
        // C1490 §III: a manual edit supersedes any stale claim.
        remove_field(&mut task, "firing");
        tasks[index] = task.clone();
        write_store(root_abs, &tasks)?;
        return Ok(UpsertOutcome { task, tasks });
    }

    if enabled && trigger_kind == "once_at" {
        let run_at = obj_get(&trigger, "runAt").and_then(|v| v.as_str()).unwrap_or_default();
        let ts = parse_local_or_iso_date(run_at)?;
        if ts <= effective_now {
            return Err(invalid_params("单次定时时间必须在未来"));
        }
    }
    let mut new_id = format!("sch-{effective_now}-{}", random_hex(4));
    let mut attempt = 0;
    while tasks.iter().any(|t| string_field(t, "id").as_deref() == Some(new_id.as_str()))
        && attempt < 8
    {
        new_id = format!("sch-{effective_now}-{}", random_hex(4));
        attempt += 1;
    }
    let task = Value::Object(
        Map::from_iter([
            ("id".to_string(), Value::from(new_id)),
            ("name".to_string(), Value::from(name)),
            ("to".to_string(), Value::from(to)),
            ("message".to_string(), Value::from(message)),
            ("trigger".to_string(), trigger),
            ("enabled".to_string(), Value::from(enabled)),
            (
                "nextRunAt".to_string(),
                if enabled {
                    normalized_next.map(Value::from).unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            ),
            ("createdAt".to_string(), Value::from(updated_at.clone())),
            ("updatedAt".to_string(), Value::from(updated_at)),
            ("runCount".to_string(), Value::from(0)),
            ("lastRunAt".to_string(), Value::Null),
            ("lastStatus".to_string(), Value::Null),
            ("lastMailId".to_string(), Value::Null),
            ("lastError".to_string(), Value::Null),
            ("completedAt".to_string(), Value::Null),
        ]),
    );
    tasks.push(task.clone());
    write_store(root_abs, &tasks)?;
    Ok(UpsertOutcome { task, tasks })
}

/// JS `upsertSchedule(projectRoot, input, {allowedRecipients, nowMs})`.
pub fn upsert_schedule(
    project_root: &Path,
    input: &Value,
    opts: UpsertOptions<'_>,
) -> Result<UpsertOutcome, codinghub_rpc_types::CoreRpcError> {
    let root_abs = resolve_absolute(project_root);
    with_project_store_lock(&root_abs, || upsert_schedule_unlocked(&root_abs, input, &opts))
}

/// JS `upsertScheduleAsync` (sync form; the store lock is taken inside).
pub fn upsert_schedule_async(
    project_root: &Path,
    input: &Value,
    opts: UpsertOptions<'_>,
) -> Result<UpsertOutcome, codinghub_rpc_types::CoreRpcError> {
    upsert_schedule(project_root, input, opts)
}

fn delete_schedule_unlocked(
    root_abs: &Path,
    id: &str,
) -> Result<DeleteOutcome, codinghub_rpc_types::CoreRpcError> {
    let target_id = normalize_id(Some(&Value::from(id)), "id")?;
    if target_id.is_empty() {
        return Err(invalid_params("id 必须是非空字符串"));
    }
    let mut tasks = read_store(root_abs);
    let index = tasks
        .iter()
        .position(|t| string_field(t, "id").as_deref() == Some(target_id.as_str()))
        .ok_or_else(|| not_found(format!("未找到计划任务：{target_id}")))?;
    tasks.remove(index);
    write_store(root_abs, &tasks)?;
    Ok(DeleteOutcome {
        deleted: true,
        id: target_id,
        tasks,
    })
}

/// JS `deleteSchedule(projectRoot, id)`.
pub fn delete_schedule(
    project_root: &Path,
    id: &str,
) -> Result<DeleteOutcome, codinghub_rpc_types::CoreRpcError> {
    let root_abs = resolve_absolute(project_root);
    with_project_store_lock(&root_abs, || delete_schedule_unlocked(&root_abs, id))
}

/// JS `deleteScheduleAsync` (sync form; the store lock is taken inside).
pub fn delete_schedule_async(
    project_root: &Path,
    id: &str,
) -> Result<DeleteOutcome, codinghub_rpc_types::CoreRpcError> {
    delete_schedule(project_root, id)
}

fn toggle_schedule_unlocked(
    root_abs: &Path,
    id: &str,
    enabled: bool,
    opts: &ToggleOptions<'_>,
) -> Result<ToggleOutcome, codinghub_rpc_types::CoreRpcError> {
    let target_id = normalize_id(Some(&Value::from(id)), "id")?;
    if target_id.is_empty() {
        return Err(invalid_params("id 必须是非空字符串"));
    }
    let effective_now = opts.now_ms;
    let mut tasks = read_store(root_abs);
    let index = tasks
        .iter()
        .position(|t| string_field(t, "id").as_deref() == Some(target_id.as_str()))
        .ok_or_else(|| not_found(format!("未找到计划任务：{target_id}")))?;
    let task_to = string_field(&tasks[index], "to").unwrap_or_default();
    if enabled
        && let Some(allowed) = opts.allowed_recipients
        && !allowed.iter().any(|a| a == &task_to)
    {
        return Err(invalid_params(format!("收件人不在允许列表内：{task_to}")));
    }
    let mut task = tasks[index].clone();
    if enabled {
        let trigger = obj_get(&task, "trigger").cloned().unwrap_or(Value::Null);
        let kind = obj_get(&trigger, "kind")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        match kind.as_str() {
            "once_at" => {
                let run_at = obj_get(&trigger, "runAt").and_then(|v| v.as_str()).unwrap_or_default();
                let parsed = parse_local_or_iso_date(run_at);
                let ts = match parsed {
                    Ok(ts) if ts > effective_now => ts,
                    _ => {
                        return Err(invalid_params(
                            "单次定时时间已过去，请先修改触发时间后再启用",
                        ))
                    }
                };
                set_field(&mut task, "nextRunAt", Value::from(millis_to_iso(ts)));
            }
            "once_delay" => {
                let delay_minutes = obj_get(&trigger, "delayMinutes").and_then(value_as_int);
                let Some(delay_minutes) = delay_minutes.filter(|d| (1..=525_600).contains(d)) else {
                    return Err(invalid_params(
                        "once_delay.delayMinutes 必须是 1..525600 的正整数",
                    ));
                };
                let existing_next = parse_stored_next_ms(obj_get(&task, "nextRunAt"));
                if existing_next.is_none_or(|ms| ms <= effective_now) {
                    set_field(
                        &mut task,
                        "nextRunAt",
                        Value::from(millis_to_iso(effective_now + delay_minutes * 60_000)),
                    );
                }
            }
            "daily" | "weekly" | "monthly" => {
                let existing_next = parse_stored_next_ms(obj_get(&task, "nextRunAt"));
                if existing_next.is_none_or(|ms| ms <= effective_now) {
                    let computed = compute_next_run_at_value(&trigger, effective_now);
                    set_field(
                        &mut task,
                        "nextRunAt",
                        computed.map(Value::from).unwrap_or(Value::Null),
                    );
                }
            }
            _ => return Err(invalid_params("计划任务触发器不合法")),
        }
        set_field(&mut task, "enabled", Value::Bool(true));
        set_field(&mut task, "completedAt", Value::Null);
    } else {
        set_field(&mut task, "enabled", Value::Bool(false));
        set_field(&mut task, "nextRunAt", Value::Null);
    }
    set_field(
        &mut task,
        "updatedAt",
        Value::from(millis_to_iso(effective_now)),
    );
    // C1490 §III: enable/disable clears any stale firing claim.
    remove_field(&mut task, "firing");
    tasks[index] = task.clone();
    write_store(root_abs, &tasks)?;
    Ok(ToggleOutcome { task, tasks })
}

/// JS `toggleSchedule(projectRoot, id, enabled, {nowMs, allowedRecipients})`.
pub fn toggle_schedule(
    project_root: &Path,
    id: &str,
    enabled: bool,
    opts: ToggleOptions<'_>,
) -> Result<ToggleOutcome, codinghub_rpc_types::CoreRpcError> {
    let root_abs = resolve_absolute(project_root);
    with_project_store_lock(&root_abs, || toggle_schedule_unlocked(&root_abs, id, enabled, &opts))
}

/// JS `toggleScheduleAsync` (sync form; the store lock is taken inside).
pub fn toggle_schedule_async(
    project_root: &Path,
    id: &str,
    enabled: bool,
    opts: ToggleOptions<'_>,
) -> Result<ToggleOutcome, codinghub_rpc_types::CoreRpcError> {
    toggle_schedule(project_root, id, enabled, opts)
}

// ---------------------------------------------------------------------------
// Delivery: runScheduleNow / tickProjectSchedules
// ---------------------------------------------------------------------------

/// Delivery payload handed to the injected deliver function (JS
/// `deliverFn({projectRoot, task, signed})`).
#[derive(Debug, Clone)]
pub struct ScheduleDelivery {
    /// Resolved project root.
    pub project_root: PathBuf,
    /// Snapshot clone of the task being fired.
    pub task: Value,
    /// Signed mail body (`formatScheduleMailBody` output).
    pub signed: String,
}

/// Successful delivery result (JS `res.mailId ?? res.id`).
#[derive(Debug, Clone, Default)]
pub struct ScheduleDeliveryResult {
    /// Delivered mail id, when the mail office reported one.
    pub mail_id: Option<String>,
}

/// Injected delivery function type (the JS `deliverFn`).
pub type ScheduleDeliverFn<'a> =
    &'a dyn Fn(&ScheduleDelivery) -> Result<ScheduleDeliveryResult, MailSendError>;

/// JS `runScheduleNow` result (`{ok, task, mailId, error}`).
#[derive(Debug, Clone)]
pub struct RunNowOutcome {
    /// Whether the immediate run delivered.
    pub ok: bool,
    /// The merged task after the run.
    pub task: Value,
    /// Delivered mail id (JS `null` semantics via `None`).
    pub mail_id: Option<String>,
    /// Delivery error text (`None` on success).
    pub error: Option<String>,
}

fn should_disable_on_error(err: &MailSendError) -> bool {
    err.should_disable_schedule()
}

/// JS `runScheduleNow(projectRoot, id, {deliverFn, nowMs})`.
///
/// Never changes the enabled state (or `nextRunAt` / `completedAt`)
/// except the auto-disable listed in the module docs. The delivery
/// itself runs outside the store lock; the merge re-reads the newest
/// on-disk task and folds back only runtime fields — a concurrently
/// deleted task's snapshot result is returned but never written back.
pub fn run_schedule_now(
    project_root: &Path,
    id: &str,
    deliver_fn: ScheduleDeliverFn<'_>,
    now_ms: i64,
) -> Result<RunNowOutcome, codinghub_rpc_types::CoreRpcError> {
    let root_abs = resolve_absolute(project_root);
    let target_id = normalize_id(Some(&Value::from(id)), "id")?;
    if target_id.is_empty() {
        return Err(invalid_params("id 必须是非空字符串"));
    }
    let effective_now = now_ms;
    let iso_now = millis_to_iso(effective_now);

    let snapshot_task = with_project_store_lock(&root_abs, || {
        let tasks = read_store(&root_abs);
        tasks
            .iter()
            .find(|t| string_field(t, "id").as_deref() == Some(target_id.as_str()))
            .cloned()
            .ok_or_else(|| not_found(format!("未找到计划任务：{target_id}")))
    })?;

    let signed = format_schedule_mail_body_value(&snapshot_task);
    let delivery = ScheduleDelivery {
        project_root: root_abs.clone(),
        task: snapshot_task.clone(),
        signed,
    };
    let (res, delivery_error) = match deliver_fn(&delivery) {
        Ok(res) => (res, None),
        Err(e) => (ScheduleDeliveryResult::default(), Some(e)),
    };
    let disable_on_error = delivery_error
        .as_ref()
        .is_some_and(should_disable_on_error);
    let error_message: Option<String> = delivery_error.as_ref().map(|e| e.message().to_string());
    let res_mail_id: Option<Value> = res.mail_id.clone().map(Value::from);

    let merged_task = with_project_store_lock(&root_abs, || -> Result<Value, codinghub_rpc_types::CoreRpcError> {
        let mut tasks = read_store(&root_abs);
        let latest_index = tasks
            .iter()
            .position(|t| string_field(t, "id").as_deref() == Some(target_id.as_str()));
        let Some(index) = latest_index else {
            // Deleted mid-delivery: report the snapshot outcome, never resurrect.
            let mut merged = snapshot_task.clone();
            set_field(
                &mut merged,
                "lastStatus",
                Value::from(if delivery_error.is_none() { "ok" } else { "error" }),
            );
            set_field(
                &mut merged,
                "lastError",
                error_message.clone().map(Value::from).unwrap_or(Value::Null),
            );
            let last_mail_id = if delivery_error.is_none() {
                res_mail_id.clone().unwrap_or(Value::Null)
            } else if disable_on_error {
                Value::Null
            } else {
                obj_get(&snapshot_task, "lastMailId").cloned().unwrap_or(Value::Null)
            };
            set_field(&mut merged, "lastMailId", last_mail_id);
            set_field(
                &mut merged,
                "runCount",
                Value::from(run_count_of(&snapshot_task).saturating_add(1)),
            );
            set_field(&mut merged, "lastRunAt", Value::from(iso_now.clone()));
            set_field(&mut merged, "updatedAt", Value::from(iso_now.clone()));
            if disable_on_error {
                set_field(&mut merged, "enabled", Value::Bool(false));
                set_field(&mut merged, "nextRunAt", Value::Null);
            }
            return Ok(merged);
        };
        let mut latest = tasks[index].clone();
        set_field(
            &mut latest,
            "lastStatus",
            Value::from(if delivery_error.is_none() { "ok" } else { "error" }),
        );
        set_field(
            &mut latest,
            "lastError",
            error_message.clone().map(Value::from).unwrap_or(Value::Null),
        );
        if delivery_error.is_none() {
            set_field(&mut latest, "lastMailId", res_mail_id.clone().unwrap_or(Value::Null));
        } else if disable_on_error {
            set_field(&mut latest, "lastMailId", Value::Null);
        }
        let next_run_count = run_count_of(&latest).saturating_add(1);
        set_field(&mut latest, "runCount", Value::from(next_run_count));
        set_field(&mut latest, "lastRunAt", Value::from(iso_now.clone()));
        set_field(&mut latest, "updatedAt", Value::from(iso_now.clone()));
        if disable_on_error {
            set_field(&mut latest, "enabled", Value::Bool(false));
            set_field(&mut latest, "nextRunAt", Value::Null);
        }
        tasks[index] = latest.clone();
        // write_store asserts the writable-root guard again, like JS.
        write_store(&root_abs, &tasks)?;
        Ok(latest)
    })?;

    let last_status = string_field(&merged_task, "lastStatus").unwrap_or_default();
    Ok(RunNowOutcome {
        ok: last_status == "ok",
        mail_id: string_field(&merged_task, "lastMailId"),
        error: string_field(&merged_task, "lastError"),
        task: merged_task,
    })
}

/// One tick delivery failure (JS `errors[]` entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickError {
    /// Task id.
    pub id: String,
    /// Task id (JS carries both keys).
    pub task_id: String,
    /// Error text.
    pub error: String,
    /// Error text (JS carries both keys).
    pub message: String,
}

/// JS `tickProjectSchedules` result.
#[derive(Debug, Clone, Default)]
pub struct TickOutcome {
    /// Ids delivered successfully this tick.
    pub triggered: Vec<String>,
    /// Per-task delivery failures.
    pub errors: Vec<TickError>,
    /// `true` when another tick for the same root is already running.
    pub skipped_busy: bool,
}

/// A persisted `firing` claim (C1480 §4): the tick writes it
/// before enqueueing the delivery, so a later write failure (or a
/// crash) leaves the task claimed and it is never delivered twice
/// — at-most-once. Any non-null `firing` value counts as claimed.
fn is_firing_claimed(task: &Value) -> bool {
    matches!(obj_get(task, "firing"), Some(v) if !v.is_null())
}

/// Per-process schedule owner token (C1490 §III): minted once per
/// process; a persisted claim carrying a different token belongs
/// to a dead/previous process.
fn schedule_owner_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| random_hex(16))
}

/// Parsed parts of a persisted `firing` claim (C1490 §III).
/// Legacy string claims carry only a timestamp (all `None` here).
struct FiringClaim {
    /// Firing instant (ISO), when recorded.
    at: Option<String>,
    /// Owning process id, when recorded.
    pid: Option<i64>,
    /// Owning process token, when recorded.
    owner_token: Option<String>,
    /// Pre-generated mail id / idempotency key, when recorded.
    mail_id: Option<String>,
    /// Idempotency key (falls back to `mail_id`).
    idempotency_key: Option<String>,
}

fn firing_claim_of(task: &Value) -> Option<FiringClaim> {
    let firing = obj_get(task, "firing")?;
    if firing.is_null() {
        return None;
    }
    let text_field = |key: &str| {
        firing
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|v| !v.trim().is_empty())
    };
    let pid = firing.get("pid").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
    });
    let mail_id = text_field("mailId").or_else(|| text_field("mail_id"));
    let idempotency_key =
        text_field("idempotencyKey").or_else(|| text_field("idempotency_key"));
    Some(FiringClaim {
        at: text_field("at").or_else(|| firing.as_str().map(str::to_string)),
        pid,
        owner_token: text_field("ownerToken").or_else(|| text_field("owner_token")),
        mail_id,
        idempotency_key,
    })
}

/// Whether a persisted claim belongs to a *different* process
/// (C1490 §III, C1501 §II.3): when the claim carries an
/// `ownerToken`, only this process's own token proves ownership
/// — the same pid under a different token is a previous
/// process's stale claim (pid reuse) and must be recovered.
/// Token-less legacy claims fall back to the pid check;
/// anything else (foreign pid/token, or an unmarked legacy
/// claim) is stale and recoverable.
fn firing_is_foreign(claim: &FiringClaim) -> bool {
    if let Some(token) = claim.owner_token.as_deref() {
        return token != schedule_owner_token();
    }
    if claim.pid == Some(std::process::id() as i64) {
        return false;
    }
    true
}

/// Search the recipient mailbox for the letter a stale firing
/// claim may already have enqueued (C1490 §III): by pre-generated
/// mail id / idempotency key first; legacy claims without either
/// fall back to the exact scheduled body. Returns the found
/// letter's id.
fn find_fired_mail(root_abs: &Path, task: &Value, claim: &FiringClaim) -> Option<String> {
    let to = string_field(task, "to").unwrap_or_default();
    if to.trim().is_empty() {
        return None;
    }
    let role = crate::rotate::lock::sanitize_role(&to);
    let mut wanted: Vec<String> = Vec::new();
    for cand in [claim.mail_id.clone(), claim.idempotency_key.clone()] {
        if let Some(cand) = cand.filter(|c| !wanted.contains(c)) {
            wanted.push(cand);
        }
    }
    for cand in &wanted {
        if let Some(rec) = codinghub_mail::mail::read_mail(root_abs, &role, cand) {
            return Some(
                rec.get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| cand.clone()),
            );
        }
    }
    let scheduled_body = format_schedule_mail_body_value(task);
    let base = root_abs.join("work").join("mail").join(&role);
    for sub in ["queue", "delivered", "dead"] {
        let Ok(entries) = std::fs::read_dir(base.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(rec) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let rec_id = rec
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    path.file_stem()
                        .map(|stem| stem.to_string_lossy().to_string())
                });
            let rec_idem = rec
                .get("idempotency_key")
                .or_else(|| rec.get("idempotencyKey"))
                .and_then(Value::as_str);
            if let Some(idem) = rec_idem
                && wanted.iter().any(|w| w == idem)
            {
                return rec_id.or_else(|| wanted.first().cloned());
            }
            if let Some(id) = &rec_id
                && wanted.iter().any(|w| w == id)
            {
                return Some(id.clone());
            }
            if wanted.is_empty() {
                // Legacy claim: match the exact scheduled body.
                for key in ["signed", "body", "text", "summary"] {
                    if let Some(body) = rec.get(key).and_then(Value::as_str)
                        && body.contains(&scheduled_body)
                    {
                        return rec_id;
                    }
                }
            }
        }
    }
    None
}

/// Recover stale `firing` claims left by a dead process (C1490
/// §III): a claim not owned by this process is resolved against
/// the recipient mailbox — found letters get their bookkeeping
/// (`lastRunAt`/`lastStatus=ok`/`nextRunAt`) completed, missing
/// ones are booked `missed` and NEVER resent. Every recovered
/// claim is cleared and the next run recomputed normally.
/// Returns the number of recovered claims.
pub fn recover_stale_firing_claims(
    project_root: &Path,
    effective_now: i64,
) -> Result<usize, codinghub_rpc_types::CoreRpcError> {
    let root_abs = resolve_absolute(project_root);
    with_project_store_lock(&root_abs, || {
        let iso_now = millis_to_iso(effective_now);
        let mut tasks = read_store(&root_abs);
        let mut recovered = 0usize;
        for task in tasks.iter_mut() {
            let Some(claim) = firing_claim_of(task) else {
                continue;
            };
            if !firing_is_foreign(&claim) {
                continue;
            }
            let found_mail_id = find_fired_mail(&root_abs, task, &claim);
            let kind = obj_get(task, "trigger")
                .and_then(|t| obj_get(t, "kind"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let is_once = kind == "once_at" || kind == "once_delay";
            let enabled_now = matches!(obj_get(task, "enabled"), Some(Value::Bool(true)));
            let run_at = claim.at.clone().unwrap_or_else(|| iso_now.clone());
            if let Some(mail_id) = found_mail_id {
                set_field(task, "lastRunAt", Value::from(run_at.clone()));
                set_field(task, "lastStatus", Value::from("ok"));
                set_field(task, "lastMailId", Value::from(mail_id));
                set_field(task, "lastError", Value::Null);
                set_field(
                    task,
                    "runCount",
                    Value::from(run_count_of(task).saturating_add(1)),
                );
                if is_once {
                    set_field(task, "enabled", Value::Bool(false));
                    set_field(task, "nextRunAt", Value::Null);
                    set_field(task, "completedAt", Value::from(run_at));
                } else if enabled_now {
                    let trigger = obj_get(task, "trigger").cloned().unwrap_or(Value::Null);
                    set_field(
                        task,
                        "nextRunAt",
                        compute_next_run_at_value(&trigger, effective_now)
                            .map(Value::from)
                            .unwrap_or(Value::Null),
                    );
                }
            } else {
                // Missed once, never resent (C1490 §III).
                set_field(task, "lastStatus", Value::from("missed"));
                set_field(
                    task,
                    "lastError",
                    Value::from(
                        "missed: stale firing claim from a dead process, mail not found in recipient mailbox; not resent",
                    ),
                );
                if is_once {
                    set_field(task, "enabled", Value::Bool(false));
                    set_field(task, "nextRunAt", Value::Null);
                    set_field(task, "completedAt", Value::from(iso_now.clone()));
                } else if enabled_now {
                    let trigger = obj_get(task, "trigger").cloned().unwrap_or(Value::Null);
                    set_field(
                        task,
                        "nextRunAt",
                        compute_next_run_at_value(&trigger, effective_now)
                            .map(Value::from)
                            .unwrap_or(Value::Null),
                    );
                }
            }
            set_field(task, "updatedAt", Value::from(iso_now.clone()));
            remove_field(task, "firing");
            recovered += 1;
        }
        if recovered > 0 {
            write_store(&root_abs, &tasks)?;
        }
        Ok(recovered)
    })
}

fn remove_field(task: &mut Value, key: &str) {
    if let Some(obj) = task.as_object_mut() {
        obj.remove(key);
    }
}

fn is_due(task: &Value, effective_now: i64) -> bool {
    if is_firing_claimed(task) {
        return false;
    }
    if !matches!(obj_get(task, "enabled"), Some(Value::Bool(true))) {
        return false;
    }
    let Some(next) = obj_get(task, "nextRunAt") else {
        return false;
    };
    if next.is_null() {
        return false;
    }
    parse_stored_next_ms(Some(next)).is_some_and(|due| due <= effective_now)
}

/// JS `tickProjectSchedules(projectRoot, {deliverFn, nowMs})`.
pub fn tick_project_schedules(
    project_root: &Path,
    deliver_fn: ScheduleDeliverFn<'_>,
    now_ms: i64,
) -> TickOutcome {
    let root_abs = resolve_absolute(project_root);
    {
        let mut active = active_ticks().lock().unwrap_or_else(|e| e.into_inner());
        if active.contains(&root_abs) {
            return TickOutcome {
                triggered: Vec::new(),
                errors: Vec::new(),
                skipped_busy: true,
            };
        }
        active.insert(root_abs.clone());
    }
    let outcome = tick_project_schedules_inner(&root_abs, deliver_fn, now_ms);
    active_ticks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&root_abs);
    outcome
}

fn tick_project_schedules_inner(
    root_abs: &Path,
    deliver_fn: ScheduleDeliverFn<'_>,
    effective_now: i64,
) -> TickOutcome {
    let iso_now = millis_to_iso(effective_now);
    // C1490 §III: recover leftover claims from dead processes
    // first (found → booked ok, missing → missed, never resent),
    // so no task wedges in `firing` forever. A recovery write
    // failure is surfaced, never swallowed.
    let mut recovery_errors: Vec<TickError> = Vec::new();
    if let Err(e) = recover_stale_firing_claims(root_abs, effective_now) {
        recovery_errors.push(TickError {
            id: "__firing_recovery__".to_string(),
            task_id: "__firing_recovery__".to_string(),
            error: e.message.clone(),
            message: e.message,
        });
    }
    let due_snapshots = with_project_store_lock(root_abs, || {
        let tasks = read_store(root_abs);
        tasks
            .iter()
            .filter(|t| is_due(t, effective_now))
            .cloned()
            .collect::<Vec<Value>>()
    });

    let mut triggered: Vec<String> = Vec::new();
    let mut errors: Vec<TickError> = recovery_errors;
    for due_snapshot in &due_snapshots {
        let due_id = string_field(due_snapshot, "id").unwrap_or_default();
        // Re-read under lock before delivering: a task disabled /
        // rescheduled / deleted during an earlier delivery in this same
        // tick must not fire from the stale snapshot.
        //
        // C1480 §4 (at-most-once): the claim is persisted BEFORE the
        // delivery is enqueued — the task is stamped `firing` and
        // the store is written while still under the lock. A claim
        // write failure is reported in `errors` and the task is
        // NOT delivered (never swallowed, never retried blind);
        // a successful claim stays on disk even if the post-delivery
        // bookkeeping write later fails, so no tick can enqueue the
        // same firing twice.
        let claim = with_project_store_lock(root_abs, || -> Result<Option<Value>, String> {
            let mut tasks = read_store(root_abs);
            let Some(index) = tasks
                .iter()
                .position(|t| string_field(t, "id").as_deref() == Some(due_id.as_str()))
            else {
                return Ok(None);
            };
            let latest = tasks[index].clone();
            if !is_due(&latest, effective_now) {
                return Ok(None);
            }
            let mut claimed = latest;
            // C1490 §III: structured claim — owning pid + process
            // token + pre-generated mail id / idempotency key, so
            // a later tick can recover a crash between enqueue
            // and bookkeeping by mailbox lookup.
            let firing_mail_id = format!(
                "{:013}-000000-{}",
                effective_now.max(0),
                random_hex(6)
            );
            let firing_claim = Value::Object(Map::from_iter([
                ("at".to_string(), Value::from(iso_now.clone())),
                (
                    "pid".to_string(),
                    Value::from(std::process::id() as i64),
                ),
                (
                    "ownerToken".to_string(),
                    Value::from(schedule_owner_token()),
                ),
                ("mailId".to_string(), Value::from(firing_mail_id.clone())),
                (
                    "idempotencyKey".to_string(),
                    Value::from(firing_mail_id),
                ),
            ]));
            set_field(&mut claimed, "firing", firing_claim);
            tasks[index] = claimed.clone();
            write_store(root_abs, &tasks).map_err(|e| e.message)?;
            Ok(Some(claimed))
        });
        let snapshot_task = match claim {
            Ok(Some(task)) => task,
            Ok(None) => continue,
            Err(msg) => {
                errors.push(TickError {
                    id: due_id.clone(),
                    task_id: due_id.clone(),
                    error: msg.clone(),
                    message: msg,
                });
                continue;
            }
        };
        let delivery = ScheduleDelivery {
            project_root: root_abs.to_path_buf(),
            task: snapshot_task.clone(),
            signed: format_schedule_mail_body_value(&snapshot_task),
        };
        let (res, delivery_error) = match deliver_fn(&delivery) {
            Ok(res) => (res, None),
            Err(e) => (ScheduleDeliveryResult::default(), Some(e)),
        };
        let error_message: Option<String> =
            delivery_error.as_ref().map(|e| e.message().to_string());
        let disable_on_error = delivery_error
            .as_ref()
            .is_some_and(should_disable_on_error);
        let snapshot_kind = obj_get(&snapshot_task, "trigger")
            .and_then(|t| obj_get(t, "kind"))
            .and_then(|k| k.as_str())
            .unwrap_or_default()
            .to_string();
        let res_mail_id = res.mail_id.clone();

        // Post-delivery bookkeeping. The write failure is NOT
        // swallowed (C1480 §4): it is surfaced in `errors` below.
        // The pre-delivery `firing` claim (already on disk) is what
        // prevents a re-fire when this write fails.
        let merge = with_project_store_lock(
            root_abs,
            || -> Result<(), codinghub_rpc_types::CoreRpcError> {
            let mut tasks = read_store(root_abs);
            let Some(index) = tasks
                .iter()
                .position(|t| string_field(t, "id").as_deref() == Some(due_id.as_str()))
            else {
                return Ok(()); // deleted mid-delivery: never resurrect
            };
            let mut latest = tasks[index].clone();
            let latest_kind = obj_get(&latest, "trigger")
                .and_then(|t| obj_get(t, "kind"))
                .and_then(|k| k.as_str())
                .unwrap_or_default()
                .to_string();
            set_field(&mut latest, "lastRunAt", Value::from(iso_now.clone()));
            set_field(&mut latest, "updatedAt", Value::from(iso_now.clone()));
            let next_run_count = run_count_of(&latest).saturating_add(1);
            set_field(&mut latest, "runCount", Value::from(next_run_count));
            if error_message.is_none() {
                set_field(&mut latest, "lastStatus", Value::from("ok"));
                set_field(
                    &mut latest,
                    "lastMailId",
                    res_mail_id.clone().map(Value::from).unwrap_or(Value::Null),
                );
                set_field(&mut latest, "lastError", Value::Null);
            } else {
                set_field(&mut latest, "lastStatus", Value::from("error"));
                set_field(
                    &mut latest,
                    "lastError",
                    Value::from(error_message.clone().expect("error branch")),
                );
                if disable_on_error {
                    set_field(&mut latest, "lastMailId", Value::Null);
                }
            }
            if disable_on_error {
                set_field(&mut latest, "enabled", Value::Bool(false));
                set_field(&mut latest, "nextRunAt", Value::Null);
            } else if (snapshot_kind == "once_at" || snapshot_kind == "once_delay")
                && latest_kind == snapshot_kind
            {
                set_field(&mut latest, "enabled", Value::Bool(false));
                set_field(&mut latest, "nextRunAt", Value::Null);
                set_field(&mut latest, "completedAt", Value::from(iso_now.clone()));
            } else if latest_kind == "daily" || latest_kind == "weekly" || latest_kind == "monthly" {
                let still_enabled = matches!(obj_get(&latest, "enabled"), Some(Value::Bool(true)));
                if still_enabled {
                    let trigger = obj_get(&latest, "trigger").cloned().unwrap_or(Value::Null);
                    let computed = compute_next_run_at_value(&trigger, effective_now);
                    set_field(
                        &mut latest,
                        "nextRunAt",
                        computed.map(Value::from).unwrap_or(Value::Null),
                    );
                }
            }
            // Delivery outcome is booked: release the claim so the
            // task's own `nextRunAt`/disabled state governs due-ness
            // from here on.
            remove_field(&mut latest, "firing");
            tasks[index] = latest;
            write_store(root_abs, &tasks)?;
            Ok(())
            },
        );
        if let Err(e) = merge {
            errors.push(TickError {
                id: due_id.clone(),
                task_id: due_id.clone(),
                error: e.message.clone(),
                message: e.message,
            });
            continue;
        }

        match &error_message {
            None => triggered.push(due_id.clone()),
            Some(msg) => errors.push(TickError {
                id: due_id.clone(),
                task_id: due_id.clone(),
                error: msg.clone(),
                message: msg.clone(),
            }),
        }
    }
    TickOutcome {
        triggered,
        errors,
        skipped_busy: false,
    }
}

// ---------------------------------------------------------------------------
// Roster recipients (L3 `nonHumanRosterRecipients` equivalent)
// ---------------------------------------------------------------------------

/// Non-human roster seat names from `ledger/roster.md` (the `## 成员`
/// table, first column), mirroring L3 `filterNonHumanMembers` +
/// `nonHumanRosterRecipients`. `None` when the roster file is
/// missing/unreadable (no roster restriction applies); `Some(vec)` —
/// possibly empty — when the roster exists.
pub fn non_human_roster_recipients(project_root: &Path) -> Option<Vec<String>> {
    let path = resolve_absolute(project_root)
        .join("ledger")
        .join("roster.md");
    let raw = std::fs::read_to_string(path).ok()?;
    // C1427: roster parsing now lives in `codinghub-project`; the
    // recipient list is the parsed member names minus `human`
    // (first-seen order, deduplicated).
    let roster = codinghub_project::roster::parse_roster_content(
        &raw,
        &codinghub_project::roster::ParseRosterOptions::default(),
    );
    let mut out: Vec<String> = Vec::new();
    for member in &roster.members {
        let name = member.name.trim();
        if name.is_empty() || name == "human" {
            continue;
        }
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_string());
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Typed conversions for the RPC layer
// ---------------------------------------------------------------------------

/// Convert a stored raw task object to the typed RPC shape (unknown
/// fields ride along in `extra`).
pub fn schedule_task_from_value(value: &Value) -> ScheduleTask {
    match serde_json::from_value::<ScheduleTask>(value.clone()) {
        Ok(task) => task,
        Err(_) => {
            let mut task = ScheduleTask::default();
            if let Some(obj) = value.as_object() {
                for (k, v) in obj {
                    task.extra.insert(k.clone(), v.clone());
                }
            }
            task
        }
    }
}

/// Convert a typed RPC task into the raw engine input object.
pub fn schedule_task_to_value(task: &ScheduleTask) -> Value {
    serde_json::to_value(task).unwrap_or_else(|_| Value::Object(Map::new()))
}

/// Convert raw stored tasks to typed RPC tasks.
pub fn schedule_tasks_from_values(tasks: &[Value]) -> Vec<ScheduleTask> {
    tasks.iter().map(schedule_task_from_value).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local_iso(ms: i64) -> DateTime<Local> {
        Local.timestamp_millis_opt(ms).single().expect("local dt")
    }

    #[test]
    fn parse_local_or_iso_variants() {
        // ISO with Z
        let v = parse_local_or_iso_date("2026-01-02T03:04:05.006Z").expect("iso z");
        assert_eq!(v, 1_767_323_045_006);
        // Offset forms equal the same instant
        assert_eq!(parse_local_or_iso_date("2026-01-02T11:04:05.006+08:00").unwrap(), v);
        assert_eq!(parse_local_or_iso_date("2026-01-02T11:04:05.006+0800").unwrap(), v);
        // Naive space-separated == local construction
        let local = parse_local_or_iso_date("2026-01-02 03:04:05").expect("naive");
        let expected = Local
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .single()
            .expect("dt")
            .timestamp_millis();
        assert_eq!(local, expected);
        // Date-only naive == local midnight
        let midnight = parse_local_or_iso_date("2026-01-02").expect("date only");
        assert_eq!(
            midnight,
            Local
                .with_ymd_and_hms(2026, 1, 2, 0, 0, 0)
                .single()
                .expect("dt")
                .timestamp_millis()
        );
        // Fraction padding: .5 -> 500ms local
        let frac = parse_local_or_iso_date("2026-01-02T03:04:05.5").expect("frac");
        assert_eq!(frac % 1000, 500);
        // Rejections: overflow day, bad month, bad hour, garbage
        for bad in [
            "2026-02-31T00:00:00",
            "2026-13-01",
            "2026-01-01T24:00:00",
            "2026-01-01T00:60:00",
            "not-a-date",
            "2026/01/01",
            "2026-01-01T00:00:00.",
            "",
        ] {
            assert!(parse_local_or_iso_date(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn compute_daily_weekly_monthly_local() {
        // Anchor: 2026-01-15 (Thursday) 10:00 local.
        let anchor = Local
            .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
            .single()
            .expect("dt")
            .timestamp_millis();
        // daily 09:00 -> tomorrow 09:00 local
        let daily = json!({"kind":"daily","hour":9,"minute":0});
        let next = compute_next_run_at_value(&daily, anchor).expect("daily");
        let nd = local_iso(parse_local_or_iso_date(&next).expect("parse back"));
        assert_eq!((nd.year(), nd.month(), nd.day(), nd.hour(), nd.minute()), (2026, 1, 16, 9, 0));
        // daily 11:30 -> today 11:30
        let daily2 = json!({"kind":"daily","hour":11,"minute":30});
        let nd2 = local_iso(parse_local_or_iso_date(&compute_next_run_at_value(&daily2, anchor).unwrap()).unwrap());
        assert_eq!((nd2.day(), nd2.hour(), nd2.minute()), (15, 11, 30));
        // weekly Thursday(4) 09:00 -> next Thursday (+7 wraps offset<=7)
        assert_eq!(Local.with_ymd_and_hms(2026,1,15,0,0,0).single().unwrap().weekday().num_days_from_sunday(), 4);
        let weekly = json!({"kind":"weekly","weekdays":[4],"hour":9,"minute":0});
        let nd3 = local_iso(parse_local_or_iso_date(&compute_next_run_at_value(&weekly, anchor).unwrap()).unwrap());
        assert_eq!((nd3.day(), nd3.hour()), (22, 9));
        // weekly with Sunday(0) wraps to the coming Sunday
        let weekly0 = json!({"kind":"weekly","weekdays":[0],"hour":9,"minute":0});
        let nd4 = local_iso(parse_local_or_iso_date(&compute_next_run_at_value(&weekly0, anchor).unwrap()).unwrap());
        assert_eq!(nd4.weekday().num_days_from_sunday(), 0);
        assert_eq!(nd4.day(), 18);
        // monthly day 31 in Feb clamps to Feb 28 (2026 not a leap year)
        let feb_anchor = Local
            .with_ymd_and_hms(2026, 2, 10, 0, 0, 0)
            .single()
            .expect("dt")
            .timestamp_millis();
        let monthly = json!({"kind":"monthly","dayOfMonth":31,"hour":8,"minute":0});
        let nd5 = local_iso(parse_local_or_iso_date(&compute_next_run_at_value(&monthly, feb_anchor).unwrap()).unwrap());
        assert_eq!((nd5.month(), nd5.day()), (2, 28));
        // monthly across year boundary: Dec 15 anchor, day 10 -> Jan 10 next year
        let dec_anchor = Local
            .with_ymd_and_hms(2026, 12, 15, 0, 0, 0)
            .single()
            .expect("dt")
            .timestamp_millis();
        let monthly10 = json!({"kind":"monthly","dayOfMonth":10,"hour":8,"minute":0});
        let nd6 = local_iso(parse_local_or_iso_date(&compute_next_run_at_value(&monthly10, dec_anchor).unwrap()).unwrap());
        assert_eq!((nd6.year(), nd6.month(), nd6.day()), (2027, 1, 10));
        // once_delay compute is always null (JS)
        assert!(compute_next_run_at_value(&json!({"kind":"once_delay","delayMinutes":5}), anchor).is_none());
        // invalid shapes -> null
        assert!(compute_next_run_at_value(&json!({"kind":"daily","hour":24,"minute":0}), anchor).is_none());
        assert!(compute_next_run_at_value(&json!({"kind":"weekly","weekdays":[],"hour":1,"minute":0}), anchor).is_none());
        assert!(compute_next_run_at_value(&json!({"kind":"bogus"}), anchor).is_none());
        assert!(compute_next_run_at_value(&json!(5), anchor).is_none());
        // past once_at -> null; future once_at -> itself normalized to Z millis
        assert!(compute_next_run_at_value(&json!({"kind":"once_at","runAt":"2020-01-01T00:00:00Z"}), anchor).is_none());
        let future = compute_next_run_at_value(&json!({"kind":"once_at","runAt":"2030-01-01T00:00:00Z"}), anchor).unwrap();
        assert_eq!(future, "2030-01-01T00:00:00.000Z");
    }

    #[test]
    fn validate_normalize_trigger_matrix() {
        let now = 1_767_230_400_000; // 2026-01-01T10:00:00Z-ish (exact value only needs consistency)
        // weekly dedup+sort
        let (trig, _next) = validate_and_normalize_trigger_value(
            &json!({"kind":"weekly","weekdays":[5,1,5,3],"hour":9,"minute":15}),
            now,
        )
        .expect("weekly");
        assert_eq!(trig["weekdays"], json!([1, 3, 5]));
        // once_delay via hours/minutes floors
        let (trig2, next2) = validate_and_normalize_trigger_value(
            &json!({"kind":"once_delay","hours":1.9,"minutes":30.7}),
            now,
        )
        .expect("once_delay hm");
        assert_eq!(trig2["delayMinutes"], json!(90));
        assert_eq!(next2, Some(millis_to_iso(now + 90 * 60_000)));
        // once_delay prefers delayMinutes, bounds enforced
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"once_delay","delayMinutes":0}), now).is_err());
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"once_delay","delayMinutes":525601}), now).is_err());
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"once_delay"}), now).is_err());
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"once_delay","hours":"2"}), now).is_err());
        // daily hour bounds via requireInt message
        let err = validate_and_normalize_trigger_value(&json!({"kind":"daily","hour":24,"minute":0}), now).expect_err("hour");
        assert!(err.message.contains("daily.hour 必须是 0..23 的整数"), "{err}");
        // monthly bounds
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"monthly","dayOfMonth":0,"hour":1,"minute":0}), now).is_err());
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"monthly","dayOfMonth":32,"hour":1,"minute":0}), now).is_err());
        // unknown kind lists kinds
        let err = validate_and_normalize_trigger_value(&json!({"kind":"yearly"}), now).expect_err("kind");
        assert!(err.message.contains("once_at|once_delay|daily|weekly|monthly"), "{err}");
        // non-object trigger
        assert!(validate_and_normalize_trigger_value(&json!(3), now).is_err());
        // once_at empty runAt
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"once_at","runAt":"  "}), now).is_err());
        // once_at overflow date rejected through parser
        assert!(validate_and_normalize_trigger_value(&json!({"kind":"once_at","runAt":"2026-02-31T00:00:00Z"}), now).is_err());
    }

    #[test]
    fn typed_trigger_roundtrip_and_weekly_dedup() {
        let typed = ScheduleTrigger::Weekly {
            weekdays: vec![5, 1, 5],
            hour: 9,
            minute: 0,
            extra: Default::default(),
        };
        let now = Local.with_ymd_and_hms(2026, 1, 15, 10, 0, 0).single().unwrap().timestamp_millis();
        let normalized = validate_and_normalize_trigger(&typed, now).expect("normalize");
        assert_eq!(normalized.trigger.kind_str(), "weekly");
        if let ScheduleTrigger::Weekly { weekdays, .. } = &normalized.trigger {
            assert_eq!(weekdays, &vec![1, 5]);
        } else {
            panic!("expected weekly, got {:?}", normalized.trigger);
        }
        assert!(compute_next_run_at(&ScheduleTrigger::OnceDelay {
            delay_minutes: Some(5),
            hours: None,
            minutes: None,
            extra: Default::default(),
        }, now).is_none());
    }

    #[test]
    fn roster_recipients_parsing() {
        let dir = tempfile::tempdir().expect("tempdir");
        // missing roster -> None
        assert!(non_human_roster_recipients(dir.path()).is_none());
        std::fs::create_dir_all(dir.path().join("ledger")).expect("mkdir");
        std::fs::write(
            dir.path().join("ledger").join("roster.md"),
            "# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 |\n|---|---|---|\n| human | human | — |\n| leader | leader | claude |\n| supervisor2 | supervisor | agy |\n\n## subcli\n\n| 名字 | 父级 |\n|---|---|\n| subcli1 | leader |\n",
        )
        .expect("write roster");
        let recipients = non_human_roster_recipients(dir.path()).expect("roster present");
        assert_eq!(recipients, vec!["leader".to_string(), "supervisor2".to_string()]);
    }
}
