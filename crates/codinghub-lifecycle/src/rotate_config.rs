//! Global rotate settings (`~/.config/codinghub/rotate-settings.json`)
//! — faithful port of `scripts/rotate-config.mjs` (135 lines).
//!
//! Semantics (JS parity):
//! - Exact 9-key schema (`warnEnabled`, `agyDbMb`, `agyJsonlMb`,
//!   `jsonlMb`, `zcodeRssMb`, `warnCooldownMin`, `prepareTimeoutMin`,
//!   `maxPrepareRetries`, `switchDeadlockMin`); defaults are frozen by
//!   D-014 and must not gain/lose keys.
//! - Write path (`writeRotateSettings`): patch must be a plain object;
//!   unknown keys are rejected; `warnEnabled` must be a boolean; numeric
//!   keys must be finite JSON numbers (null / bool / string / array are
//!   rejected, no implicit conversion) and are clamped to
//!   `NUMERIC_LIMITS`; the file is untouched on any rejection.
//! - Read path (`readRotateSettings`): fail-safe sanitization — unknown
//!   keys dropped from the typed view, bad / missing values fall back to
//!   defaults, out-of-range numbers clamped (with the JS implicit
//!   `Number()` conversion on read).
//! - Persistence is same-directory tmp + rename atomic; this crate also
//!   applies `0600` (Stage 185 requirement).
//!
//! RPC types (`RotateSettings` etc.) carry unknown file fields in
//! `extra`; those round-trip through read/write verbatim (e.g. the real
//! file's `autoRotateProjects`), while patch-level unknown keys are
//! still rejected exactly as in JS.

use crate::error::invalid_params;
use codinghub_project::test_guard::process_env;
use crate::traits::{atomic_write_0600, js_to_number, js_to_string, js_typeof};
use codinghub_rpc_types::{CoreRpcError, RotateSettings, RotateSettingsGetResult};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The exact 9 schema keys, in `DEFAULT_ROTATE_SETTINGS` declaration order.
pub const ROTATE_SETTINGS_KEYS: &[&str] = &[
    "warnEnabled",
    "agyDbMb",
    "agyJsonlMb",
    "jsonlMb",
    "zcodeRssMb",
    "warnCooldownMin",
    "prepareTimeoutMin",
    "maxPrepareRetries",
    "switchDeadlockMin",
];

/// JS `DEFAULT_ROTATE_SETTINGS` (frozen): factory defaults.
pub fn default_rotate_settings() -> RotateSettings {
    RotateSettings::default()
}

/// Numeric limits `{min, max}` per key (`NUMERIC_LIMITS` in JS).
fn numeric_limits(key: &str) -> Option<(f64, f64)> {
    match key {
        "agyDbMb" | "agyJsonlMb" | "jsonlMb" => Some((1.0, 4096.0)),
        "zcodeRssMb" => Some((128.0, 65536.0)),
        "warnCooldownMin" => Some((1.0, 1440.0)),
        "prepareTimeoutMin" => Some((1.0, 60.0)),
        "maxPrepareRetries" => Some((0.0, 10.0)),
        "switchDeadlockMin" => Some((1.0, 120.0)),
        _ => None,
    }
}

/// JS `clampNumeric(key, value)`: read-path implicit `Number()` conversion
/// then clamp; `null` (NaN) when not finite / unknown key. The typed
/// settings store integers, so the clamped float truncates to `i64`.
fn clamp_numeric_f64(key: &str, value: &Value) -> Option<f64> {
    let (min, max) = numeric_limits(key)?;
    let v = js_to_number(value)?;
    if !v.is_finite() {
        return None;
    }
    Some(v.clamp(min, max))
}

fn clamp_numeric_i64(key: &str, value: &Value) -> Option<i64> {
    clamp_numeric_f64(key, value).map(|v| v as i64)
}

/// JS `getRotateSettingsPath`: `CODINGHUB_ROTATE_SETTINGS_FILE` override
/// (trimmed non-empty, used verbatim) else
/// `~/.config/codinghub/rotate-settings.json`.
pub fn get_rotate_settings_path_with_env(env: Option<&HashMap<String, String>>) -> PathBuf {
    let override_raw = match env {
        Some(map) => map.get("CODINGHUB_ROTATE_SETTINGS_FILE").cloned().unwrap_or_default(),
        None => std::env::var("CODINGHUB_ROTATE_SETTINGS_FILE").unwrap_or_default(),
    };
    if !override_raw.trim().is_empty() {
        return PathBuf::from(override_raw);
    }
    codinghub_project::test_guard::home_dir_path(env)
        .join(".config")
        .join("codinghub")
        .join("rotate-settings.json")
}

/// JS `getRotateSettingsPath()` (process env).
pub fn get_rotate_settings_path() -> PathBuf {
    get_rotate_settings_path_with_env(None)
}

/// JS `sanitizeSettings(raw)`: default-filled, known-keys-only typed
/// view (unknown top-level fields are preserved into `extra` so they
/// round-trip; see module docs).
pub fn sanitize_rotate_settings(raw: &Value) -> RotateSettings {
    let mut out = RotateSettings::default();
    let Some(obj) = raw.as_object() else {
        return out;
    };
    for (key, value) in obj {
        match key.as_str() {
            "warnEnabled" => {
                if let Value::Bool(b) = value {
                    out.warn_enabled = *b;
                }
            }
            "agyDbMb" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.agy_db_mb = v;
                }
            }
            "agyJsonlMb" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.agy_jsonl_mb = v;
                }
            }
            "jsonlMb" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.jsonl_mb = v;
                }
            }
            "zcodeRssMb" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.zcode_rss_mb = v;
                }
            }
            "warnCooldownMin" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.warn_cooldown_min = v;
                }
            }
            "prepareTimeoutMin" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.prepare_timeout_min = v;
                }
            }
            "maxPrepareRetries" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.max_prepare_retries = v;
                }
            }
            "switchDeadlockMin" => {
                if let Some(v) = clamp_numeric_i64(key, value) {
                    out.switch_deadlock_min = v;
                }
            }
            other => {
                out.extra.insert(other.to_string(), value.clone());
            }
        }
    }
    out
}

/// JS `readRotateSettings()` bound to an explicit path: missing or
/// corrupt file returns a defaults copy (fail-safe, never throws).
pub fn read_rotate_settings(settings_path: &Path) -> RotateSettings {
    if !settings_path.is_file() {
        return RotateSettings::default();
    }
    match std::fs::read_to_string(settings_path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(v) => sanitize_rotate_settings(&v),
            Err(_) => RotateSettings::default(),
        },
        Err(_) => RotateSettings::default(),
    }
}

/// JS `readRotateSettings()` (path from `CODINGHUB_ROTATE_SETTINGS_FILE`
/// or the default global path).
pub fn read_rotate_settings_default() -> RotateSettings {
    read_rotate_settings(&get_rotate_settings_path())
}

fn serialize_settings(settings: &RotateSettings) -> Result<String, CoreRpcError> {
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| crate::error::internal(format!("failed to serialize rotate settings: {e}")))?;
    Ok(format!("{json}\n"))
}

/// JS `writeRotateSettings(patch)` bound to an explicit path: strict
/// patch merge + atomic `0600` write; returns the full written settings.
pub fn write_rotate_settings(
    settings_path: &Path,
    patch: &Value,
) -> Result<RotateSettings, CoreRpcError> {
    let Some(patch_obj) = patch.as_object() else {
        return Err(invalid_params("writeRotateSettings(patch)：patch 必须是普通对象"));
    };
    let unknown: Vec<&str> = patch_obj
        .keys()
        .map(String::as_str)
        .filter(|k| !ROTATE_SETTINGS_KEYS.contains(k))
        .collect();
    if !unknown.is_empty() {
        return Err(invalid_params(format!(
            "未知配置键：{}（允许键：{}）",
            unknown.join("、"),
            ROTATE_SETTINGS_KEYS.join("、")
        )));
    }
    let mut next = read_rotate_settings(settings_path);
    for (key, value) in patch_obj {
        if key == "warnEnabled" {
            match value {
                Value::Bool(b) => next.warn_enabled = *b,
                other => {
                    return Err(invalid_params(format!(
                        "warnEnabled 必须是布尔值，收到：{}",
                        js_typeof(other)
                    )));
                }
            }
            continue;
        }
        // Strict write gate: only finite JSON numbers; null / bool /
        // string / array are rejected without implicit conversion and
        // the on-disk file stays byte-identical.
        let finite_number = match value {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            _ => None,
        };
        let Some(clamped) = finite_number
            .and_then(|f| clamp_numeric_f64(key, &Value::from(f)))
            .map(|v| v as i64)
        else {
            return Err(invalid_params(format!(
                "{key} 必须是有限数值，收到：{}",
                js_to_string(value)
            )));
        };
        match key.as_str() {
            "agyDbMb" => next.agy_db_mb = clamped,
            "agyJsonlMb" => next.agy_jsonl_mb = clamped,
            "jsonlMb" => next.jsonl_mb = clamped,
            "zcodeRssMb" => next.zcode_rss_mb = clamped,
            "warnCooldownMin" => next.warn_cooldown_min = clamped,
            "prepareTimeoutMin" => next.prepare_timeout_min = clamped,
            "maxPrepareRetries" => next.max_prepare_retries = clamped,
            "switchDeadlockMin" => next.switch_deadlock_min = clamped,
            _ => unreachable!("validated against ROTATE_SETTINGS_KEYS"),
        }
    }
    let content = serialize_settings(&next)?;
    atomic_write_0600(settings_path, &content)?;
    Ok(next)
}

/// JS `writeRotateSettings(patch)` (default path).
pub fn write_rotate_settings_default(patch: &Value) -> Result<RotateSettings, CoreRpcError> {
    write_rotate_settings(&get_rotate_settings_path(), patch)
}

/// JS `resetRotateSettings()` bound to an explicit path: atomic write of
/// the full defaults; returns them.
pub fn reset_rotate_settings(settings_path: &Path) -> Result<RotateSettings, CoreRpcError> {
    let defaults = RotateSettings::default();
    let content = serialize_settings(&defaults)?;
    atomic_write_0600(settings_path, &content)?;
    Ok(defaults)
}

/// JS `resetRotateSettings()` (default path).
pub fn reset_rotate_settings_default() -> Result<RotateSettings, CoreRpcError> {
    reset_rotate_settings(&get_rotate_settings_path())
}

// ---------------------------------------------------------------------------
// RPC-facing results (`rotate.settingsGet` / `rotate.settingsSave` / reset)
// ---------------------------------------------------------------------------

pub(crate) fn get_result(settings_path: &Path, settings: RotateSettings) -> RotateSettingsGetResult {
    RotateSettingsGetResult {
        ok: Some(true),
        settings: Some(settings),
        defaults: Some(RotateSettings::default()),
        path: Some(Some(settings_path.to_string_lossy().to_string())),
        extra: Default::default(),
    }
}

/// `rotate.settingsGet` result for an explicit settings path.
pub fn rotate_settings_get_result(settings_path: &Path) -> RotateSettingsGetResult {
    get_result(settings_path, read_rotate_settings(settings_path))
}

/// `rotate.settingsSave` (raw patch object): strict merge over the
/// current settings, returns the `settingsGet`-shaped result.
pub fn rotate_settings_save_patch(
    settings_path: &Path,
    patch_obj: &Map<String, Value>,
) -> Result<RotateSettingsGetResult, CoreRpcError> {
    let next = write_rotate_settings(settings_path, &Value::Object(patch_obj.clone()))?;
    Ok(get_result(settings_path, next))
}

/// `rotate.settingsReset` result for an explicit settings path.
pub fn rotate_settings_reset_result(
    settings_path: &Path,
) -> Result<RotateSettingsGetResult, CoreRpcError> {
    let defaults = reset_rotate_settings(settings_path)?;
    Ok(get_result(settings_path, defaults))
}

/// Resolve the `settings` / `patch` carrier of a raw save-params object
/// (`{settings:{...}}`, `{patch:{...}}`, or a flat patch object). A
/// top-level `projectRoot` in the flat form is stripped (global
/// settings; the carrier is accepted for symmetry, as in JS).
pub fn rotate_settings_save_raw(
    settings_path: &Path,
    params: &Value,
) -> Result<RotateSettingsGetResult, CoreRpcError> {
    let Some(obj) = params.as_object() else {
        return Err(invalid_params("rotate.settingsSave patch 必须是普通对象"));
    };
    let carrier = obj.get("settings").or_else(|| obj.get("patch"));
    let (patch_value, strip_project_root) = match carrier {
        Some(v) => (v.clone(), false),
        None => (params.clone(), true),
    };
    let Some(mut patch_obj) = patch_value.as_object().cloned() else {
        return Err(invalid_params("rotate.settingsSave patch 必须是普通对象"));
    };
    if strip_project_root {
        patch_obj.remove("projectRoot");
    }
    rotate_settings_save_patch(settings_path, &patch_obj)
}

/// Re-exported so callers do not need a second env type.
pub fn env_file_map() -> HashMap<String, String> {
    process_env()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn file_mode(path: &Path) -> u32 {
        #[cfg(unix)]
        {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            0o666
        }
    }

    #[test]
    fn defaults_and_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotate-settings.json");
        let read = read_rotate_settings(&path);
        assert_eq!(read, RotateSettings::default());
        assert_eq!(read.agy_db_mb, 50);
        assert_eq!(read.jsonl_mb, 16);
        assert_eq!(read.zcode_rss_mb, 2000);
        assert_eq!(read.warn_cooldown_min, 60);
        assert_eq!(read.prepare_timeout_min, 3);
        assert_eq!(read.max_prepare_retries, 2);
        assert_eq!(read.switch_deadlock_min, 5);
        assert!(read.warn_enabled);
    }

    #[test]
    fn write_clamps_and_persists_0600() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("rotate-settings.json");
        let next = write_rotate_settings(
            &path,
            &json!({"agyDbMb": 99999, "prepareTimeoutMin": 0, "warnEnabled": false, "maxPrepareRetries": -3}),
        )
        .expect("write");
        assert_eq!(next.agy_db_mb, 4096);
        assert_eq!(next.prepare_timeout_min, 1);
        assert!(!next.warn_enabled);
        assert_eq!(next.max_prepare_retries, 0);
        assert_eq!(read_rotate_settings(&path).agy_db_mb, 4096);
        assert_eq!(file_mode(&path), 0o600);
        // No tmp residue.
        let names: Vec<String> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("readdir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["rotate-settings.json".to_string()]);
    }

    #[test]
    fn write_rejects_bad_types_and_unknown_keys_without_touching_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotate-settings.json");
        write_rotate_settings(&path, &json!({"agyDbMb": 42})).expect("seed");
        let before = std::fs::read_to_string(&path).expect("read");
        for patch in [
            json!({"agyDbMb": "42"}),
            json!({"agyDbMb": null}),
            json!({"agyDbMb": true}),
            json!({"agyDbMb": [42]}),
            json!({"warnEnabled": "yes"}),
            json!({"warnEnabled": 1}),
            json!({"bogusKey": 1}),
            json!([1, 2]),
            json!(null),
        ] {
            let err = write_rotate_settings(&path, &patch).expect_err("must reject");
            assert_eq!(err.code, "INVALID_PARAMS", "{patch} -> {err}");
            assert_eq!(err.exit_code, 2);
            assert_eq!(std::fs::read_to_string(&path).expect("read"), before, "disk untouched for {patch}");
        }
        let err = write_rotate_settings(&path, &json!({"nope": 1})).expect_err("unknown");
        assert!(err.message.contains("未知配置键"), "{err}");
    }

    #[test]
    fn read_sanitizes_leniently_and_preserves_unknown_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotate-settings.json");
        std::fs::write(
            &path,
            r#"{"warnEnabled":"not-a-bool","agyDbMb":99999,"jsonlMb":"24","zcodeRssMb":true,"prepareTimeoutMin":null,"autoRotateProjects":["/x"],"extraNum":7}"#,
        )
        .expect("seed corrupt-ish file");
        let read = read_rotate_settings(&path);
        assert!(read.warn_enabled, "non-bool warnEnabled falls back to default true");
        assert_eq!(read.agy_db_mb, 4096, "clamped");
        assert_eq!(read.jsonl_mb, 24, "JS Number(string) on read");
        assert_eq!(read.zcode_rss_mb, 128, "JS Number(true)=1 clamped to min 128");
        assert_eq!(read.prepare_timeout_min, 1, "JS Number(null)=0 clamped to min 1");
        assert_eq!(read.extra.get("extraNum"), Some(&json!(7)));
        // Writing preserves unknown fields.
        let next = write_rotate_settings(&path, &json!({"agyDbMb": 10})).expect("write");
        assert_eq!(next.extra.get("autoRotateProjects"), Some(&json!(["/x"])));
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(raw.get("autoRotateProjects"), Some(&json!(["/x"])));
        assert_eq!(raw.get("agyDbMb"), Some(&json!(10)));
    }

    #[test]
    fn corrupt_file_reads_defaults_and_reset_restores() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rotate-settings.json");
        std::fs::write(&path, "{not json").expect("seed");
        assert_eq!(read_rotate_settings(&path), RotateSettings::default());
        write_rotate_settings(&path, &json!({"agyDbMb": 5})).expect("write");
        let reset = reset_rotate_settings(&path).expect("reset");
        assert_eq!(reset, RotateSettings::default());
        assert_eq!(read_rotate_settings(&path), RotateSettings::default());
        assert_eq!(file_mode(&path), 0o600);
    }

    #[test]
    fn settings_path_env_override() {
        let mut map = HashMap::new();
        map.insert(
            "CODINGHUB_ROTATE_SETTINGS_FILE".to_string(),
            "  /tmp/custom-rotate.json  ".to_string(),
        );
        // JS returns the override string verbatim (no trim of the value
        // itself beyond the emptiness check).
        let p = get_rotate_settings_path_with_env(Some(&map));
        assert_eq!(p, PathBuf::from("  /tmp/custom-rotate.json  "));
        let empty = HashMap::from([("CODINGHUB_ROTATE_SETTINGS_FILE".to_string(), "   ".to_string())]);
        let p2 = get_rotate_settings_path_with_env(Some(&empty));
        assert!(p2.ends_with(".config/codinghub/rotate-settings.json"), "{p2:?}");
    }
}
