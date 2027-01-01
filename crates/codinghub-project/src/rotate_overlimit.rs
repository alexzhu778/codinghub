//! Session over-threshold two-tier reminders, hysteresis state machine and
//! delivery-hold shared state — 1:1 port of `scripts/rotate-overlimit.mjs`
//! (435 lines, stage 169 W4/W5).
//!
//! State file: `<projectRoot>/work/runtime/rotate-overlimit.json` (never
//! `work/status/`), written atomically (same-directory tmp + rename) plus a
//! directory lock with owner token, mirroring the JS writer. One deliberate
//! task-mandated deviation: the file and its tmp are created `0600`
//! (the JS `writeFileSync` relies on the umask default mode). Missing or
//! corrupt state reads as "no record" (fail-open, never blocks delivery).
//!
//! Persisted shapes are [`RotateOverlimitFile`] / [`RotateOverlimitSeat`]
//! from `codinghub-rpc-types`, field-for-field aligned with the JS objects
//! (including explicit `null` vs absent-key via the rpc-types
//! `Option<Option<T>>` fields: entries constructed here always carry the
//! JS keys, with `Some(None)` serialising as `null`).
//!
//! Environment convention: every env-dependent entry point has a
//! `*_with_env` core taking a required `&HashMap<String, String>` map; the
//! `Option<&HashMap>` forms are thin shells delegating with `None` = the
//! process environment (via [`crate::test_guard::process_env`]).

use crate::path_util::{now_ms, random_hex};
use codinghub_rpc_types::{RotateOverlimitFile, RotateOverlimitSeat};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// JS `ROTATE_OVERLIMIT_VERSION`.
pub const ROTATE_OVERLIMIT_VERSION: u32 = 1;
/// JS `ROTATE_REQUIRE_RATIO` (require tier at 110% of threshold).
pub const ROTATE_REQUIRE_RATIO: f64 = 1.10;
/// JS `OVER_THRESHOLD_BADGE_DELAY_MS` (default badge delay, ms).
pub const OVER_THRESHOLD_BADGE_DELAY_MS: i64 = 0;
/// JS `ROTATE_PASSABLE_SYSTEM_CODES`: system codes allowed through a
/// delivery hold (structured codes only, never free-text matching).
pub const ROTATE_PASSABLE_SYSTEM_CODES: [&str; 10] = [
    "rotate_instruct",
    "rotate_first_sentence",
    "rotate_advise",
    "rotate_require",
    "rotate_required_leader",
    "rotate_warn",
    "rotate_retry",
    "rotate_blocked",
    "rotate_complete",
    "watchdog_revived",
];

/// JS `Number(value)` for the scalar shapes accepted here; `None` = NaN.
fn js_number(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return Some(0.0);
    }
    match s {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    if let Some(hex) = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok().map(|v| v as f64);
    }
    let plausible = s
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'));
    if !plausible {
        return None;
    }
    s.parse::<f64>().ok()
}

/// JS `Number(v) || fallback`: absent/0/NaN fall back, everything else kept.
fn js_or(value: Option<f64>, fallback: f64) -> f64 {
    match value {
        Some(v) if v != 0.0 && !v.is_nan() => v,
        _ => fallback,
    }
}

/// Explicit-env core: JS `getOverThresholdBadgeDelayMs(env)` against the
/// given map only (`>=1000` ms integer override, else the default 0).
pub fn get_over_threshold_badge_delay_ms_with_env(env: &HashMap<String, String>) -> i64 {
    let Some(raw) = env.get("CODINGHUB_OVER_THRESHOLD_BADGE_DELAY_MS") else {
        return OVER_THRESHOLD_BADGE_DELAY_MS;
    };
    if raw.is_empty() {
        return OVER_THRESHOLD_BADGE_DELAY_MS;
    }
    match js_number(raw) {
        Some(n) if n.is_finite() && n.fract() == 0.0 && n >= 1000.0 => n as i64,
        _ => OVER_THRESHOLD_BADGE_DELAY_MS,
    }
}

/// Thin shell delegating to [`get_over_threshold_badge_delay_ms_with_env`]:
/// `None` reads the process environment, `Some(env)` uses that map only
/// (JS `getOverThresholdBadgeDelayMs(env = process.env)`).
pub fn get_over_threshold_badge_delay_ms(env: Option<&HashMap<String, String>>) -> i64 {
    match env {
        Some(map) => get_over_threshold_badge_delay_ms_with_env(map),
        None => get_over_threshold_badge_delay_ms_with_env(&crate::test_guard::process_env()),
    }
}

/// Explicit-env core: JS `isRotateOverlimitV2Enabled(env)` against the
/// given map only (default enabled; `0`/`false`/`off` disable, case-folded).
pub fn is_rotate_overlimit_v2_enabled_with_env(env: &HashMap<String, String>) -> bool {
    let raw = env
        .get("CODINGHUB_ROTATE_OVERLIMIT_V2")
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_else(|| "1".to_string());
    raw != "0" && raw != "false" && raw != "off"
}

/// Thin shell delegating to [`is_rotate_overlimit_v2_enabled_with_env`]:
/// `None` reads the process environment, `Some(env)` uses that map only
/// (JS `isRotateOverlimitV2Enabled(env = process.env)`).
pub fn is_rotate_overlimit_v2_enabled(env: Option<&HashMap<String, String>>) -> bool {
    match env {
        Some(map) => is_rotate_overlimit_v2_enabled_with_env(map),
        None => is_rotate_overlimit_v2_enabled_with_env(&crate::test_guard::process_env()),
    }
}

/// JS `rotateOverlimitFilePath(root)`: `<root>/work/runtime/rotate-overlimit.json`.
pub fn rotate_overlimit_file_path(root: &Path) -> PathBuf {
    root.join("work")
        .join("runtime")
        .join("rotate-overlimit.json")
}

/// Empty state (`{v: 1, seats: {}}`, JS `emptyState()`).
fn empty_state() -> RotateOverlimitFile {
    RotateOverlimitFile {
        v: ROTATE_OVERLIMIT_VERSION,
        ..Default::default()
    }
}

/// JS `readRotateOverlimitState(root)`: missing/corrupt/structurally
/// invalid files read as no record (never errors); the returned version
/// is always normalised to [`ROTATE_OVERLIMIT_VERSION`] and top-level
/// unknown keys are dropped (JS constructs `{v, seats}` fresh), while
/// per-seat unknown fields survive via the rpc-types `extra` flatten.
pub fn read_rotate_overlimit_state(root: &Path) -> RotateOverlimitFile {
    if root.as_os_str().is_empty() {
        return empty_state();
    }
    let file = rotate_overlimit_file_path(root);
    if !file.exists() {
        return empty_state();
    }
    let Ok(raw) = std::fs::read_to_string(&file) else {
        return empty_state();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return empty_state();
    };
    if !value.is_object() {
        return empty_state();
    }
    match serde_json::from_str::<RotateOverlimitFile>(&raw) {
        Ok(mut parsed) => {
            parsed.v = ROTATE_OVERLIMIT_VERSION;
            parsed.extra = Default::default();
            parsed
        }
        Err(_) => {
            // Salvage per-seat: keep every entry that still deserialises
            // into the rpc-types shape (JS keeps raw seats; entries whose
            // known fields have unusable types are dropped here — they
            // fail every typed check in JS consumers as well).
            let mut file = empty_state();
            if let Some(seats) = value.get("seats").and_then(Value::as_object) {
                for (role, seat_value) in seats {
                    if let Ok(seat) =
                        serde_json::from_value::<RotateOverlimitSeat>(seat_value.clone())
                    {
                        file.seats.insert(role.clone(), seat);
                    }
                }
            }
            file
        }
    }
}

/// Atomic write (`{file}.tmp-<pid>-<now>-<rand>`, `0600`, rename, tmp
/// cleanup); returns whether the rename landed.
fn atomic_write_json(file: &Path, obj: &RotateOverlimitFile) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut content) = serde_json::to_string_pretty(obj) else {
        return false;
    };
    content.push('\n');
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}-{}",
        file.display(),
        std::process::id(),
        now_ms(),
        random_hex(16)
    ));
    let write_and_rename = || -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut handle = opts.open(&tmp)?;
        handle.write_all(content.as_bytes())?;
        drop(handle);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, file)
    };
    match write_and_rename() {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
            }
            true
        }
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

/// Read the lock-owner token (`""` when unreadable, JS `readLockOwner`).
fn read_lock_owner(lock_dir: &Path) -> String {
    std::fs::read_to_string(lock_dir.join("owner"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Directory lock with owner token + stale takeover (JS
/// `withOverlimitLock`, 2000 ms wait / 15000 ms stale); `None` = skipped.
fn with_overlimit_lock<R, F>(root: &Path, f: F) -> Option<R>
where
    F: FnOnce() -> R,
{
    let runtime_dir = root.join("work").join("runtime");
    std::fs::create_dir_all(&runtime_dir).ok()?;
    let lock_dir = runtime_dir.join(".rotate-overlimit.lock");
    let owner_token = format!(
        "{}-{}-{}",
        std::process::id(),
        now_ms(),
        random_hex(16)
    );
    let deadline = Instant::now() + Duration::from_millis(2000);
    let mut acquired = false;
    while Instant::now() <= deadline {
        match std::fs::create_dir(&lock_dir) {
            Ok(()) => {
                let _ = std::fs::write(lock_dir.join("owner"), &owner_token);
                acquired = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&lock_dir)
                    .and_then(|md| md.modified())
                    .ok()
                    .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                    .is_some_and(|age| age > Duration::from_millis(15_000));
                if stale {
                    let owner_before = read_lock_owner(&lock_dir);
                    if owner_before == read_lock_owner(&lock_dir) {
                        let _ = std::fs::remove_dir_all(&lock_dir);
                        continue;
                    }
                }
            }
            Err(_) => break,
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    if !acquired {
        return None;
    }
    let value = f();
    if read_lock_owner(&lock_dir) == owner_token {
        let _ = std::fs::remove_dir_all(&lock_dir);
    }
    Some(value)
}

/// JS `updateRotateOverlimitState(root, updater)`: atomic read-modify-write
/// under the directory lock (never a bare write); the normalised result
/// (`{v: 1, seats}`) is returned, or the freshly-read state when the lock
/// could not be taken within the timeout (the write is then skipped).
/// Empty `root` returns the empty state without touching disk.
pub fn update_rotate_overlimit_state<F>(root: &Path, updater: F) -> RotateOverlimitFile
where
    F: FnOnce(&mut RotateOverlimitFile),
{
    if root.as_os_str().is_empty() {
        return empty_state();
    }
    let run = with_overlimit_lock(root, || {
        let mut state = read_rotate_overlimit_state(root);
        updater(&mut state);
        state.v = ROTATE_OVERLIMIT_VERSION;
        state.extra = Default::default();
        let _ = atomic_write_json(&rotate_overlimit_file_path(root), &state);
        state
    });
    match run {
        Some(value) => value,
        None => read_rotate_overlimit_state(root),
    }
}

/// Storage measurement input (JS `storage` object): `dbBytes` (agy db),
/// `jsonlBytes` (agy jsonl / generic jsonl), `rssMb` (zcode), and an
/// optional display label override. `None` fields are absent in JS terms;
/// non-finite values are rejected exactly like `Number.isFinite` checks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StorageMeasurement {
    /// JS `dbBytes` (agy database bytes).
    pub db_bytes: Option<f64>,
    /// JS `jsonlBytes` (agy/generic jsonl bytes).
    pub jsonl_bytes: Option<f64>,
    /// JS `rssMb` (zcode RSS in MiB).
    pub rss_mb: Option<f64>,
    /// JS `displayLabel` override for the human-readable metric label.
    pub display_label: Option<String>,
}

/// Threshold settings input (JS `settings` object): every field is
/// optional and `0`/`NaN` fall back per JS `Number(v) || default`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RotateOverlimitSettings {
    /// JS `agyDbMb` (default 50).
    pub agy_db_mb: Option<f64>,
    /// JS `agyJsonlMb` (default 8).
    pub agy_jsonl_mb: Option<f64>,
    /// JS `jsonlMb` (default 16).
    pub jsonl_mb: Option<f64>,
    /// JS `zcodeRssMb` (default 2000, floored at 128).
    pub zcode_rss_mb: Option<f64>,
    /// JS `warnCooldownMin` (default 60, floored at 1).
    pub warn_cooldown_min: Option<f64>,
}

/// JS `measureStorageRatio` result: the winning candidate plus
/// `requireBytes = ceil(thresholdBytes * 1.10)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageMetric {
    /// JS `measuredBytes`.
    pub measured_bytes: f64,
    /// JS `thresholdBytes`.
    pub threshold_bytes: f64,
    /// JS `ratio` (measured / threshold).
    pub ratio: f64,
    /// JS `metricLabel` (e.g. `"17.0 MB"`).
    pub metric_label: String,
    /// JS `requireBytes`.
    pub require_bytes: f64,
}

/// JS `Math.round` (half toward +infinity on ties).
fn js_round(v: f64) -> f64 {
    (v + 0.5).floor()
}

/// JS `measureStorageRatio(storage, settings)`: agy checks db and jsonl
/// (when db is measurable) and takes the maximum ratio; otherwise the
/// generic jsonl, else zcode RSS. `None` when nothing is measurable.
pub fn measure_storage_ratio(
    storage: Option<&StorageMeasurement>,
    settings: &RotateOverlimitSettings,
) -> Option<StorageMetric> {
    let storage = storage?;
    const MB: f64 = 1024.0 * 1024.0;
    let label_for = |bytes: f64| -> String {
        match storage.display_label.as_ref() {
            Some(label) if !label.is_empty() => label.clone(),
            _ => format!("{:.1} MB", bytes / MB),
        }
    };
    let mut candidates: Vec<StorageMetric> = Vec::new();
    let db_finite = storage.db_bytes.is_some_and(|v| v.is_finite());
    if db_finite {
        let db = storage.db_bytes.unwrap_or_default();
        let th_db = js_or(settings.agy_db_mb, 50.0).max(1.0) * MB;
        candidates.push(StorageMetric {
            measured_bytes: db,
            threshold_bytes: th_db,
            ratio: db / th_db,
            metric_label: label_for(db),
            require_bytes: 0.0,
        });
        if let Some(jsonl) = storage.jsonl_bytes.filter(|v| v.is_finite()) {
            let th_j = js_or(settings.agy_jsonl_mb, 8.0).max(1.0) * MB;
            candidates.push(StorageMetric {
                measured_bytes: jsonl,
                threshold_bytes: th_j,
                ratio: jsonl / th_j,
                metric_label: label_for(jsonl),
                require_bytes: 0.0,
            });
        }
    } else if let Some(jsonl) = storage.jsonl_bytes.filter(|v| v.is_finite()) {
        let th = js_or(settings.jsonl_mb, 16.0).max(1.0) * MB;
        candidates.push(StorageMetric {
            measured_bytes: jsonl,
            threshold_bytes: th,
            ratio: jsonl / th,
            metric_label: label_for(jsonl),
            require_bytes: 0.0,
        });
    } else if let Some(rss_mb) = storage.rss_mb.filter(|v| v.is_finite()) {
        let th_mb = js_or(settings.zcode_rss_mb, 2000.0).max(128.0);
        candidates.push(StorageMetric {
            measured_bytes: js_round(rss_mb * MB),
            threshold_bytes: js_round(th_mb * MB),
            ratio: rss_mb / th_mb,
            metric_label: match storage.display_label.as_ref() {
                Some(label) if !label.is_empty() => label.clone(),
                _ => format!("{} MB", js_round(rss_mb) as i64),
            },
            require_bytes: 0.0,
        });
    }
    candidates.sort_by(|a, b| {
        b.ratio
            .partial_cmp(&a.ratio)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut best = candidates.into_iter().next()?;
    best.require_bytes = (best.threshold_bytes * ROTATE_REQUIRE_RATIO).ceil();
    Some(best)
}

/// JS `normNativeId`: trimmed id, with empty/`—`/`?` reading as unbound.
fn norm_native_id(value: Option<&str>) -> Option<String> {
    let s = value?.trim();
    if s.is_empty() || s == "—" || s == "?" {
        None
    } else {
        Some(s.to_string())
    }
}

/// Bound native id of an entry (absent/`null` both read as unbound).
fn entry_bound(entry: &RotateOverlimitSeat) -> Option<&str> {
    entry
        .bound_native_id
        .as_ref()
        .and_then(|inner| inner.as_deref())
}

/// JS `prev?.field ?? null`: a present value survives, absent/`null` -> `Some(None)`.
fn preserve_double<T: Clone>(field: &Option<Option<T>>) -> Option<Option<T>> {
    match field {
        Some(Some(v)) => Some(Some(v.clone())),
        _ => Some(None),
    }
}

/// JS truthiness of a timestamp-ms field (present, non-zero).
fn timestamp_present(field: &Option<Option<i64>>) -> bool {
    matches!(field, Some(Some(n)) if *n != 0)
}

/// Inputs for [`evaluate_rotate_overlimit_step`] (JS destructured object).
#[derive(Debug, Clone, Default)]
pub struct EvaluateRotateOverlimitParams {
    /// Seat role (JS `role`, default `""`).
    pub role: String,
    /// Roster position (JS `position`, default `None` -> falls back to role).
    pub position: Option<String>,
    /// JS `isSMode` (single-seat mode; forces the hold exemption).
    pub is_s_mode: bool,
    /// Current native session id (JS `nativeId`).
    pub native_id: Option<String>,
    /// Current storage measurement (JS `storage`).
    pub storage: Option<StorageMeasurement>,
    /// Threshold/cooldown settings (JS `settings`).
    pub settings: RotateOverlimitSettings,
    /// Whether the seat is currently idle (JS `seatIdle`, default false).
    pub seat_idle: bool,
    /// Previous persisted entry for this seat (JS `prevEntry`).
    pub prev_entry: Option<RotateOverlimitSeat>,
    /// Step clock in epoch ms (JS `nowMs`; `0` = wall clock now).
    pub now_ms: i64,
}

/// Outcome of [`evaluate_rotate_overlimit_step`] (JS return object):
/// `clearReason`/`nextEntry`/`metric` are always present (`null` when
/// none); `notifyLeader` is present only on the send branches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluateRotateOverlimitOutcome {
    /// JS `action`: `clear`/`none`/`send_require`/`send_advise`.
    pub action: String,
    /// JS `clearReason` (`session_changed`/`storage_unmeasurable`/`below_threshold`).
    pub clear_reason: Option<String>,
    /// JS `notifyLeader` (absent = `None`, outside the send branches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_leader: Option<bool>,
    /// JS `nextEntry` to persist for the seat (`None` = remove the entry).
    pub next_entry: Option<RotateOverlimitSeat>,
    /// JS `releaseHold`: whether a delivery hold must be released now.
    pub release_hold: bool,
    /// JS `metric`: the measurement behind this step, when measurable.
    pub metric: Option<StorageMetric>,
}

/// JS `evaluateRotateOverlimitStep({...})`: two-tier reminders with
/// `<100%` hysteresis. Session-id change clears immediately; ratio < 1
/// clears; `>=110%` sends `rotate_require` once regardless of seat
/// busy/idle (and notifies the leader outside leader/S mode); `100..110%`
/// sends `rotate_advise` subject to `warnCooldownMin`, and never
/// downgrades an entry that already entered the require tier.
pub fn evaluate_rotate_overlimit_step(
    params: &EvaluateRotateOverlimitParams,
) -> EvaluateRotateOverlimitOutcome {
    let now_ms = if params.now_ms == 0 {
        now_ms()
    } else {
        params.now_ms
    };
    let cur_native = norm_native_id(params.native_id.as_deref());
    let prev = params.prev_entry.as_ref();
    let prev_native = prev.and_then(|e| norm_native_id(entry_bound(e)));
    let is_leader = params.position.as_deref() == Some("leader") || params.role == "leader";
    let exempt_hold = is_leader || params.is_s_mode || cur_native.is_none();

    if let (Some(prev_entry), Some(prev_id), Some(cur_id)) = (prev, prev_native.clone(), cur_native.clone())
        && prev_id != cur_id
    {
        return EvaluateRotateOverlimitOutcome {
            action: "clear".to_string(),
            clear_reason: Some("session_changed".to_string()),
            notify_leader: None,
            next_entry: None,
            release_hold: prev_entry.hold_active,
            metric: None,
        };
    }

    let Some(metric) = measure_storage_ratio(params.storage.as_ref(), &params.settings) else {
        if prev.is_some_and(|e| e.hold_active) {
            return EvaluateRotateOverlimitOutcome {
                action: "clear".to_string(),
                clear_reason: Some("storage_unmeasurable".to_string()),
                notify_leader: None,
                next_entry: None,
                release_hold: true,
                metric: None,
            };
        }
        return EvaluateRotateOverlimitOutcome {
            action: "none".to_string(),
            clear_reason: None,
            notify_leader: None,
            next_entry: params.prev_entry.clone(),
            release_hold: false,
            metric: None,
        };
    };

    if metric.ratio < 1.0 {
        if prev.is_some() {
            return EvaluateRotateOverlimitOutcome {
                action: "clear".to_string(),
                clear_reason: Some("below_threshold".to_string()),
                notify_leader: None,
                next_entry: None,
                release_hold: prev.is_some_and(|e| e.hold_active),
                metric: Some(metric),
            };
        }
        return EvaluateRotateOverlimitOutcome {
            action: "none".to_string(),
            clear_reason: None,
            notify_leader: None,
            next_entry: None,
            release_hold: false,
            metric: Some(metric),
        };
    }

    let tier = if metric.ratio >= ROTATE_REQUIRE_RATIO {
        "require"
    } else {
        "advise"
    };
    let base_entry = RotateOverlimitSeat {
        role: params.role.clone(),
        position: match &params.position {
            Some(p) => p.clone(),
            None => params.role.clone(),
        },
        bound_native_id: match cur_native.clone().or_else(|| prev_native.clone()) {
            Some(id) => Some(Some(id)),
            None => Some(None),
        },
        threshold_bytes: metric.threshold_bytes as i64,
        require_bytes: metric.require_bytes as i64,
        last_measured_bytes: metric.measured_bytes as i64,
        last_ratio: metric.ratio,
        metric_label: metric.metric_label.clone(),
        tier: if prev.is_some_and(|e| timestamp_present(&e.require_sent_at_ms)) {
            "require".to_string()
        } else {
            tier.to_string()
        },
        observed_busy_at_ms: prev.map_or(Some(None), |e| preserve_double(&e.observed_busy_at_ms)),
        advise_sent_at_ms: prev.map_or(Some(None), |e| preserve_double(&e.advise_sent_at_ms)),
        require_letter_id: prev.map_or(Some(None), |e| preserve_double(&e.require_letter_id)),
        require_sent_at_ms: prev.map_or(Some(None), |e| preserve_double(&e.require_sent_at_ms)),
        require_delivered_at_ms: prev
            .map_or(Some(None), |e| preserve_double(&e.require_delivered_at_ms)),
        leader_notified_at_ms: prev.map_or(Some(None), |e| {
            preserve_double(&e.leader_notified_at_ms)
        }),
        hold_active: !exempt_hold && prev.is_some_and(|e| e.hold_active),
        exempt_hold,
        extra: Default::default(),
    };

    if tier == "require" {
        let cooldown_ms = js_or(params.settings.warn_cooldown_min, 60.0).max(1.0) * 60_000.0;
        let first_require = !timestamp_present(&base_entry.require_sent_at_ms);
        let exempt_re_remind = exempt_hold
            && matches!(base_entry.require_sent_at_ms, Some(Some(sent)) if (now_ms - sent) as f64 >= cooldown_ms);
        if first_require || exempt_re_remind {
            let notify_leader = first_require && !is_leader && !params.is_s_mode;
            let mut next_entry = base_entry;
            next_entry.tier = "require".to_string();
            next_entry.require_sent_at_ms = Some(Some(now_ms));
            if first_require {
                next_entry.leader_notified_at_ms = if notify_leader {
                    Some(Some(now_ms))
                } else {
                    Some(None)
                };
            }
            if exempt_hold {
                next_entry.hold_active = false;
            }
            return EvaluateRotateOverlimitOutcome {
                action: "send_require".to_string(),
                clear_reason: None,
                notify_leader: Some(notify_leader),
                next_entry: Some(next_entry),
                release_hold: false,
                metric: Some(metric),
            };
        }
        return EvaluateRotateOverlimitOutcome {
            action: "none".to_string(),
            clear_reason: None,
            notify_leader: None,
            next_entry: Some(base_entry),
            release_hold: false,
            metric: Some(metric),
        };
    }

    // 1.00 <= ratio < 1.10 and idle: require-tier hysteresis never downgrades.
    if timestamp_present(&base_entry.require_sent_at_ms) {
        return EvaluateRotateOverlimitOutcome {
            action: "none".to_string(),
            clear_reason: None,
            notify_leader: None,
            next_entry: Some(base_entry),
            release_hold: false,
            metric: Some(metric),
        };
    }

    let cooldown_ms = js_or(params.settings.warn_cooldown_min, 60.0).max(1.0) * 60_000.0;
    let advise_due = match &base_entry.advise_sent_at_ms {
        Some(Some(sent_at)) => (now_ms - sent_at) as f64 >= cooldown_ms,
        _ => true,
    };
    if advise_due {
        let mut next_entry = base_entry;
        next_entry.tier = "advise".to_string();
        next_entry.advise_sent_at_ms = Some(Some(now_ms));
        return EvaluateRotateOverlimitOutcome {
            action: "send_advise".to_string(),
            clear_reason: None,
            notify_leader: Some(false),
            next_entry: Some(next_entry),
            release_hold: false,
            metric: Some(metric),
        };
    }

    EvaluateRotateOverlimitOutcome {
        action: "none".to_string(),
        clear_reason: None,
        notify_leader: None,
        next_entry: Some(base_entry),
        release_hold: false,
        metric: Some(metric),
    }
}

/// JS `String(value ?? '')` for the scalar letter fields.
fn js_string_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => "[object Object]".to_string(),
    }
}

/// Core passability check on extracted fields (JS `isRotatePassableLetter`
/// body): human letters always pass; system letters pass only via the
/// structured-code whitelist, or the legacy `from == "rotate"` fallback
/// when no (non-blank) system code is present.
pub fn is_rotate_passable_letter_fields(
    from: &str,
    system: bool,
    system_code: Option<&str>,
) -> bool {
    if from == "human" {
        return true;
    }
    if !system {
        return false;
    }
    if let Some(code) = system_code {
        let trimmed = code.trim();
        if !trimmed.is_empty() {
            return ROTATE_PASSABLE_SYSTEM_CODES.contains(&trimmed);
        }
    }
    from == "rotate"
}

/// JS `isRotatePassableLetter(letter)` on a JSON letter object: human
/// senders always pass; non-system letters never do; system letters are
/// matched on the trimmed structured `systemCode` whitelist only.
pub fn is_rotate_passable_letter(letter: &Value) -> bool {
    let Some(obj) = letter.as_object() else {
        return false;
    };
    let from = obj
        .get("from")
        .map(js_string_value)
        .unwrap_or_default();
    let system = obj.get("system") == Some(&Value::Bool(true));
    let system_code = obj
        .get("systemCode")
        .and_then(Value::as_str)
        .map(str::to_string);
    is_rotate_passable_letter_fields(&from, system, system_code.as_deref())
}

/// Explicit-env core: JS `isSeatHoldActiveForRotate(root, role, opts)`
/// against the given map only (fail-open: V2 off, seat gone, corrupt
/// state, exempt hold, unbound or changed native id all read `false`).
pub fn is_seat_hold_active_for_rotate_with_env(
    root: &Path,
    role: &str,
    current_native_id: Option<&str>,
    env: &HashMap<String, String>,
    roster_member_exists: bool,
) -> bool {
    if !is_rotate_overlimit_v2_enabled_with_env(env) {
        return false;
    }
    if !roster_member_exists || root.as_os_str().is_empty() || role.is_empty() {
        return false;
    }
    let state = read_rotate_overlimit_state(root);
    let Some(entry) = state.seats.get(role) else {
        return false;
    };
    if !entry.hold_active || entry.exempt_hold {
        return false;
    }
    let Some(bound) = norm_native_id(entry_bound(entry)) else {
        return false;
    };
    match norm_native_id(current_native_id) {
        Some(cur) => cur == bound,
        None => false,
    }
}

/// Thin shell delegating to [`is_seat_hold_active_for_rotate_with_env`]:
/// `None` env reads the process environment (JS `env = process.env`
/// default in the options object).
pub fn is_seat_hold_active_for_rotate(
    root: &Path,
    role: &str,
    current_native_id: Option<&str>,
    env: Option<&HashMap<String, String>>,
    roster_member_exists: bool,
) -> bool {
    match env {
        Some(map) => is_seat_hold_active_for_rotate_with_env(
            root,
            role,
            current_native_id,
            map,
            roster_member_exists,
        ),
        None => is_seat_hold_active_for_rotate_with_env(
            root,
            role,
            current_native_id,
            &crate::test_guard::process_env(),
            roster_member_exists,
        ),
    }
}

/// Outcome of [`mark_rotate_require_delivered`] (JS `{updated, holdActive}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkRotateRequireDeliveredOutcome {
    /// Whether the seat entry matched and was updated.
    pub updated: bool,
    /// Whether the delivery hold is now active for the seat.
    pub hold_active: bool,
}

/// JS `markRotateRequireDelivered(root, role, letterId, nowMs)`: atomically
/// activate the delivery hold the moment the require letter lands (zero
/// lost ticks); exempt or unbound seats never activate `holdActive`.
/// `now_ms` of `None` is the wall clock (JS `Date.now()` default).
pub fn mark_rotate_require_delivered(
    root: &Path,
    role: &str,
    letter_id: &str,
    now_ms: Option<i64>,
) -> MarkRotateRequireDeliveredOutcome {
    if root.as_os_str().is_empty() || role.is_empty() || letter_id.is_empty() {
        return MarkRotateRequireDeliveredOutcome {
            updated: false,
            hold_active: false,
        };
    }
    let now = now_ms.unwrap_or_else(crate::path_util::now_ms);
    let mut outcome = MarkRotateRequireDeliveredOutcome {
        updated: false,
        hold_active: false,
    };
    update_rotate_overlimit_state(root, |state| {
        let Some(entry) = state.seats.get_mut(role) else {
            return;
        };
        let entry_letter = entry
            .require_letter_id
            .as_ref()
            .and_then(|inner| inner.as_deref());
        if entry_letter != Some(letter_id) {
            return;
        }
        let delivered_at = match entry.require_delivered_at_ms {
            Some(Some(n)) if n > 0 => n,
            _ => now,
        };
        let can_hold = !entry.exempt_hold && norm_native_id(entry_bound(entry)).is_some();
        entry.require_delivered_at_ms = Some(Some(delivered_at));
        entry.hold_active = can_hold;
        outcome.updated = true;
        outcome.hold_active = can_hold;
    });
    outcome
}

/// JS `clearRotateOverlimitSeat(root, role)`: remove one seat's overlimit
/// record; returns whether an entry was present (the state file is still
/// normalised-written by the update, exactly like JS).
pub fn clear_rotate_overlimit_seat(root: &Path, role: &str) -> bool {
    if root.as_os_str().is_empty() || role.is_empty() {
        return false;
    }
    let mut removed = false;
    update_rotate_overlimit_state(root, |state| {
        if state.seats.shift_remove(role).is_some() {
            removed = true;
        }
    });
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn params_at(ratio_bytes: f64, idle: bool) -> EvaluateRotateOverlimitParams {
        EvaluateRotateOverlimitParams {
            role: "supervisor".to_string(),
            position: Some("supervisor".to_string()),
            native_id: Some("native-1".to_string()),
            storage: Some(StorageMeasurement {
                jsonl_bytes: Some(ratio_bytes),
                ..Default::default()
            }),
            seat_idle: idle,
            now_ms: 1_700_000_000_000,
            ..Default::default()
        }
    }

    #[test]
    fn badge_delay_and_v2_switch_matrix() {
        assert_eq!(get_over_threshold_badge_delay_ms_with_env(&env(&[])), 0);
        assert_eq!(
            get_over_threshold_badge_delay_ms_with_env(&env(&[
                ("CODINGHUB_OVER_THRESHOLD_BADGE_DELAY_MS", "5000")
            ])),
            5000
        );
        assert_eq!(
            get_over_threshold_badge_delay_ms_with_env(&env(&[
                ("CODINGHUB_OVER_THRESHOLD_BADGE_DELAY_MS", "999")
            ])),
            0
        );
        assert_eq!(
            get_over_threshold_badge_delay_ms_with_env(&env(&[
                ("CODINGHUB_OVER_THRESHOLD_BADGE_DELAY_MS", "1000.5")
            ])),
            0
        );
        assert_eq!(
            get_over_threshold_badge_delay_ms_with_env(&env(&[
                ("CODINGHUB_OVER_THRESHOLD_BADGE_DELAY_MS", "abc")
            ])),
            0
        );
        assert!(is_rotate_overlimit_v2_enabled_with_env(&env(&[])));
        assert!(!is_rotate_overlimit_v2_enabled_with_env(&env(&[
            ("CODINGHUB_ROTATE_OVERLIMIT_V2", "0")
        ])));
        assert!(!is_rotate_overlimit_v2_enabled_with_env(&env(&[
            ("CODINGHUB_ROTATE_OVERLIMIT_V2", " FALSE ")
        ])));
        assert!(!is_rotate_overlimit_v2_enabled_with_env(&env(&[
            ("CODINGHUB_ROTATE_OVERLIMIT_V2", "off")
        ])));
        assert!(is_rotate_overlimit_v2_enabled_with_env(&env(&[
            ("CODINGHUB_ROTATE_OVERLIMIT_V2", "yes")
        ])));
    }

    #[test]
    fn measure_ratio_branches() {
        let settings = RotateOverlimitSettings::default();
        // generic jsonl: 24 MiB vs 16 MiB default -> 1.5
        let m = measure_storage_ratio(
            Some(&StorageMeasurement {
                jsonl_bytes: Some(24.0 * 1024.0 * 1024.0),
                ..Default::default()
            }),
            &settings,
        )
        .expect("metric");
        assert_eq!(m.ratio, 1.5);
        assert_eq!(m.threshold_bytes, 16.0 * 1024.0 * 1024.0);
        assert_eq!(m.metric_label, "24.0 MB");
        assert_eq!(m.require_bytes, (16.0f64 * 1024.0 * 1024.0 * 1.10).ceil());
        // agy: db present -> jsonl judged against agyJsonlMb (8), max wins
        let m2 = measure_storage_ratio(
            Some(&StorageMeasurement {
                db_bytes: Some(50.0 * 1024.0 * 1024.0),
                jsonl_bytes: Some(12.0 * 1024.0 * 1024.0),
                ..Default::default()
            }),
            &settings,
        )
        .expect("metric");
        assert_eq!(m2.ratio, 1.5);
        assert_eq!(m2.threshold_bytes, 8.0 * 1024.0 * 1024.0);
        // zcode rss
        let m3 = measure_storage_ratio(
            Some(&StorageMeasurement {
                rss_mb: Some(3000.0),
                ..Default::default()
            }),
            &settings,
        )
        .expect("metric");
        assert_eq!(m3.ratio, 1.5);
        assert_eq!(m3.metric_label, "3000 MB");
        // nothing measurable
        assert!(measure_storage_ratio(None, &settings).is_none());
        assert!(measure_storage_ratio(Some(&StorageMeasurement::default()), &settings).is_none());
        // custom settings + display label override
        let custom = RotateOverlimitSettings {
            jsonl_mb: Some(10.0),
            ..Default::default()
        };
        let m4 = measure_storage_ratio(
            Some(&StorageMeasurement {
                jsonl_bytes: Some(10.0 * 1024.0 * 1024.0),
                display_label: Some("CUSTOM".to_string()),
                ..Default::default()
            }),
            &custom,
        )
        .expect("metric");
        assert_eq!(m4.ratio, 1.0);
        assert_eq!(m4.metric_label, "CUSTOM");
    }

    #[test]
    fn evaluate_advise_require_and_hysteresis() {
        let mb = 1024.0 * 1024.0;
        // below threshold, no prev -> none
        let out = evaluate_rotate_overlimit_step(&params_at(8.0 * mb, true));
        assert_eq!(out.action, "none");
        assert!(out.next_entry.is_none());
        // advise at 1.05 idle
        let out = evaluate_rotate_overlimit_step(&params_at(16.8 * mb, true));
        assert_eq!(out.action, "send_advise");
        assert_eq!(out.notify_leader, Some(false));
        let advise_entry = out.next_entry.clone().expect("entry");
        assert_eq!(advise_entry.tier, "advise");
        assert_eq!(
            advise_entry.advise_sent_at_ms,
            Some(Some(1_700_000_000_000))
        );
        // advise again within cooldown -> none (same entry clock)
        let mut p2 = params_at(16.8 * mb, true);
        p2.prev_entry = Some(advise_entry.clone());
        p2.now_ms = 1_700_000_000_000 + 60_000;
        assert_eq!(evaluate_rotate_overlimit_step(&p2).action, "none");
        // advise after cooldown (61 min) -> send again
        p2.now_ms = 1_700_000_000_000 + 61 * 60_000;
        assert_eq!(evaluate_rotate_overlimit_step(&p2).action, "send_advise");
        // require at 1.2 idle -> send_require + leader notify (supervisor)
        let out = evaluate_rotate_overlimit_step(&params_at(19.2 * mb, true));
        assert_eq!(out.action, "send_require");
        assert_eq!(out.notify_leader, Some(true));
        let require_entry = out.next_entry.clone().expect("entry");
        assert_eq!(require_entry.tier, "require");
        assert_eq!(
            require_entry.require_sent_at_ms,
            Some(Some(1_700_000_000_000))
        );
        assert_eq!(
            require_entry.leader_notified_at_ms,
            Some(Some(1_700_000_000_000))
        );
        // hysteresis: drop to 1.05 with require already sent -> none, tier stays require
        let mut p3 = params_at(16.8 * mb, true);
        p3.prev_entry = Some(require_entry.clone());
        let out3 = evaluate_rotate_overlimit_step(&p3);
        assert_eq!(out3.action, "none");
        assert_eq!(out3.next_entry.expect("entry").tier, "require");
        // busy at require ratio -> immediate send_require (no idle wait)
        let out4 = evaluate_rotate_overlimit_step(&params_at(19.2 * mb, false));
        assert_eq!(out4.action, "send_require");
        assert_eq!(out4.notify_leader, Some(true));
        assert_eq!(
            out4.next_entry.expect("entry").require_sent_at_ms,
            Some(Some(1_700_000_000_000))
        );
        // session change clears even above threshold
        let mut p5 = params_at(19.2 * mb, true);
        p5.native_id = Some("native-2".to_string());
        let mut prev = require_entry.clone();
        prev.hold_active = true;
        p5.prev_entry = Some(prev);
        let out5 = evaluate_rotate_overlimit_step(&p5);
        assert_eq!(out5.action, "clear");
        assert_eq!(out5.clear_reason.as_deref(), Some("session_changed"));
        assert!(out5.release_hold);
        assert!(out5.next_entry.is_none());
        // leader is exempt from holds and gets no leader-notify
        let mut p6 = params_at(19.2 * mb, true);
        p6.role = "leader".to_string();
        p6.position = Some("leader".to_string());
        let out6 = evaluate_rotate_overlimit_step(&p6);
        assert_eq!(out6.notify_leader, Some(false));
        assert!(out6.next_entry.expect("entry").exempt_hold);
    }

    #[test]
    fn passable_letter_matrix() {
        assert!(is_rotate_passable_letter(
            &json!({"from": "human", "system": false})
        ));
        assert!(is_rotate_passable_letter(
            &json!({"from": "watchdog", "system": true, "systemCode": "rotate_require"})
        ));
        assert!(!is_rotate_passable_letter(
            &json!({"from": "watchdog", "system": true, "systemCode": "mail_notify"})
        ));
        assert!(is_rotate_passable_letter(
            &json!({"from": "rotate", "system": true})
        ));
        assert!(!is_rotate_passable_letter(
            &json!({"from": "leader", "system": true})
        ));
        assert!(!is_rotate_passable_letter(&json!({"from": "human2"})));
        assert!(!is_rotate_passable_letter(&Value::Null));
        assert!(!is_rotate_passable_letter(&json!("x")));
        // blank systemCode falls back to the legacy from check
        assert!(is_rotate_passable_letter(
            &json!({"from": "rotate", "system": true, "systemCode": "  "})
        ));
    }

    #[test]
    fn persistence_roundtrip_hold_and_clear() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let mb = 1024.0 * 1024.0;
        // empty read
        let st = read_rotate_overlimit_state(root);
        assert_eq!(st.v, 1);
        assert!(st.seats.is_empty());
        // drive require entry, assign the letter id like the watchdog caller
        let out = evaluate_rotate_overlimit_step(&params_at(19.2 * mb, true));
        let mut entry = out.next_entry.expect("entry");
        entry.require_letter_id = Some(Some("letter-1".to_string()));
        let written = update_rotate_overlimit_state(root, |state| {
            state.seats.insert("supervisor".to_string(), entry.clone());
        });
        assert_eq!(written.seats.len(), 1);
        let file = rotate_overlimit_file_path(root);
        assert!(file.ends_with("work/runtime/rotate-overlimit.json"));
        assert_eq!(file.parent().unwrap().parent().unwrap(), root.join("work"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "state file must be 0600");
        }
        // mismatched letter id -> not updated; matching -> hold activates
        let miss = mark_rotate_require_delivered(root, "supervisor", "other", Some(1_700_000_100_000));
        assert!(!miss.updated && !miss.hold_active);
        let hit = mark_rotate_require_delivered(
            root,
            "supervisor",
            "letter-1",
            Some(1_700_000_100_000),
        );
        assert!(hit.updated && hit.hold_active);
        let e = env(&[]);
        assert!(is_seat_hold_active_for_rotate_with_env(
            root,
            "supervisor",
            Some("native-1"),
            &e,
            true
        ));
        // changed native id -> not held
        assert!(!is_seat_hold_active_for_rotate_with_env(
            root,
            "supervisor",
            Some("native-9"),
            &e,
            true
        ));
        // V2 off via env -> not held
        let off = env(&[("CODINGHUB_ROTATE_OVERLIMIT_V2", "0")]);
        assert!(!is_seat_hold_active_for_rotate_with_env(
            root,
            "supervisor",
            Some("native-1"),
            &off,
            true
        ));
        // clear removes exactly once, second clear reports false
        assert!(clear_rotate_overlimit_seat(root, "supervisor"));
        assert!(!clear_rotate_overlimit_seat(root, "supervisor"));
        assert!(read_rotate_overlimit_state(root).seats.is_empty());
        // corrupt file -> fail-open empty
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{not json").unwrap();
        assert!(read_rotate_overlimit_state(root).seats.is_empty());
        std::fs::write(&file, "{\"seats\": []}").unwrap();
        assert!(read_rotate_overlimit_state(root).seats.is_empty());
        std::fs::write(&file, "[1,2]").unwrap();
        assert!(read_rotate_overlimit_state(root).seats.is_empty());
        // empty-root guards never touch disk / never report success
        assert!(!clear_rotate_overlimit_seat(Path::new(""), "x"));
        assert_eq!(
            mark_rotate_require_delivered(Path::new(""), "x", "y", Some(1)),
            MarkRotateRequireDeliveredOutcome {
                updated: false,
                hold_active: false
            }
        );
    }

    #[test]
    fn busy_over_100pct_sends_advise_immediately_and_respects_cooldown() {
        let mb = 1024.0 * 1024.0;
        let t0 = 1_700_000_000_000i64;
        let mut p1 = params_at(16.8 * mb, false);
        p1.now_ms = t0;
        let out1 = evaluate_rotate_overlimit_step(&p1);
        assert_eq!(out1.action, "send_advise");
        let entry = out1.next_entry.expect("advise entry");
        assert_eq!(entry.advise_sent_at_ms, Some(Some(t0)));
        // Within the 60-minute cooldown: no duplicate advise.
        let mut p2 = params_at(16.8 * mb, false);
        p2.now_ms = t0 + 59 * 60_000;
        p2.prev_entry = Some(entry.clone());
        assert_eq!(evaluate_rotate_overlimit_step(&p2).action, "none");
        // After the 60-minute cooldown: advise is due again.
        let mut p3 = params_at(16.8 * mb, false);
        p3.now_ms = t0 + 61 * 60_000;
        p3.prev_entry = Some(entry);
        assert_eq!(evaluate_rotate_overlimit_step(&p3).action, "send_advise");
    }

    #[test]
    fn busy_over_110pct_sends_require_immediately() {
        let mb = 1024.0 * 1024.0;
        let t0 = 1_700_000_000_000i64;
        let mut p1 = params_at(19.2 * mb, false);
        p1.now_ms = t0;
        let out1 = evaluate_rotate_overlimit_step(&p1);
        assert_eq!(out1.action, "send_require");
        assert_eq!(out1.notify_leader, Some(true));
        let entry = out1.next_entry.expect("require entry");
        assert_eq!(entry.tier, "require");
        assert_eq!(entry.require_sent_at_ms, Some(Some(t0)));
        assert!(!entry.hold_active);
        // Already-sent require is not duplicated on the next busy tick.
        let mut p2 = params_at(19.2 * mb, false);
        p2.now_ms = t0 + 60_000;
        p2.prev_entry = Some(entry);
        assert_eq!(evaluate_rotate_overlimit_step(&p2).action, "none");
    }

    #[test]
    fn busy_leader_over_110pct_sends_require_without_hold() {
        let mb = 1024.0 * 1024.0;
        let t0 = 1_700_000_000_000i64;
        let mut p1 = params_at(19.2 * mb, false);
        p1.role = "leader".to_string();
        p1.position = Some("leader".to_string());
        p1.now_ms = t0;
        let out1 = evaluate_rotate_overlimit_step(&p1);
        assert_eq!(out1.action, "send_require");
        assert_eq!(out1.notify_leader, Some(false));
        let entry = out1.next_entry.expect("leader require entry");
        assert!(entry.exempt_hold);
        assert!(!entry.hold_active);
    }

    #[test]
    fn t855_busy_immediate_reminders_and_leader_never_auto_rotates() {
        let mb = 1024.0 * 1024.0;
        let t0 = 1_700_000_000_000i64;
        // 1) Regular seat busy >= 110% sends require immediately at t0.
        let mut p1 = params_at(19.2 * mb, false);
        p1.now_ms = t0;
        let out1 = evaluate_rotate_overlimit_step(&p1);
        assert_eq!(out1.action, "send_require");
        assert_eq!(out1.notify_leader, Some(true));
        let entry1 = out1.next_entry.expect("require entry");
        assert_eq!(entry1.require_sent_at_ms, Some(Some(t0)));
        assert!(!entry1.hold_active);
        // 2) Still busy within cooldown -> no duplicate require.
        let mut p2 = params_at(19.2 * mb, false);
        p2.now_ms = t0 + 60_000;
        p2.prev_entry = Some(entry1);
        assert_eq!(evaluate_rotate_overlimit_step(&p2).action, "none");
        // 3) Busy 100..110% sends advise immediately, then respects 60m cooldown.
        let mut a1 = params_at(16.8 * mb, false);
        a1.now_ms = t0;
        let aout1 = evaluate_rotate_overlimit_step(&a1);
        assert_eq!(aout1.action, "send_advise");
        let advise_entry = aout1.next_entry.expect("advise entry");
        let mut a2 = params_at(16.8 * mb, false);
        a2.now_ms = t0 + 60_000;
        a2.prev_entry = Some(advise_entry.clone());
        assert_eq!(evaluate_rotate_overlimit_step(&a2).action, "none");
        let mut a3 = params_at(16.8 * mb, false);
        a3.now_ms = t0 + 61 * 60_000;
        a3.prev_entry = Some(advise_entry);
        assert_eq!(evaluate_rotate_overlimit_step(&a3).action, "send_advise");
        // 4) Leader busy >= 110%: reminder only, exempt_hold stays true, hold_active stays false.
        let mut lp1 = params_at(19.2 * mb, false);
        lp1.role = "leader".to_string();
        lp1.position = Some("leader".to_string());
        lp1.now_ms = t0;
        let lout1 = evaluate_rotate_overlimit_step(&lp1);
        assert_eq!(lout1.action, "send_require");
        assert_eq!(lout1.notify_leader, Some(false));
        let lentry1 = lout1.next_entry.expect("leader require entry");
        assert!(lentry1.exempt_hold, "leader must remain exempt from holds/auto-rotate");
        assert!(!lentry1.hold_active, "leader must never activate hold");
        // 5) Leader periodic re-remind after warn_cooldown_min (30m) — still exempt_hold, never auto-rotates.
        let mut lp3 = params_at(19.2 * mb, true);
        lp3.role = "leader".to_string();
        lp3.position = Some("leader".to_string());
        lp3.settings.warn_cooldown_min = Some(30.0);
        lp3.now_ms = t0 + 40 * 60_000;
        lp3.prev_entry = Some(lentry1);
        let lout3 = evaluate_rotate_overlimit_step(&lp3);
        assert_eq!(lout3.action, "send_require");
        let lentry3 = lout3.next_entry.expect("leader re-remind entry");
        assert!(lentry3.exempt_hold);
        assert!(!lentry3.hold_active);
    }
}
