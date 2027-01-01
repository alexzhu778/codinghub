//! Global concurrency limits (`~/.config/codinghub/limits.json`, C1670).
//! Single source: re-exports `maxWrite`/`maxRunning` defaults, bounds & path from `codinghub_subcli::jobs`.

use crate::{error::invalid_params, traits::atomic_write_0600};
use codinghub_rpc_types::{CoreRpcError, ExtraFields, LimitsConfig, LimitsGetResult};
pub use codinghub_subcli::jobs::{
    DEFAULT_MAX_RUNNING, DEFAULT_MAX_WRITE, LIMITS_MAX_RUNNING_MAX, LIMITS_MAX_RUNNING_MIN,
    LIMITS_MAX_WRITE_MAX, LIMITS_MAX_WRITE_MIN, resolve_limits_file_path,
};
use serde_json::{Map, Value, json};
use std::{collections::{BTreeMap, HashMap}, path::{Path, PathBuf}};

pub const DEFAULT_BUILD_SLOTS: i64 = 1;
pub const LIMITS_BUILD_SLOTS_MIN: i64 = 1;
pub const LIMITS_BUILD_SLOTS_MAX: i64 = 3;

pub fn default_limits() -> LimitsConfig {
    LimitsConfig { max_write: DEFAULT_MAX_WRITE, max_running: DEFAULT_MAX_RUNNING, build_slots: DEFAULT_BUILD_SLOTS }
}
pub fn limits_ranges_value() -> Value {
    json!({
        "maxWrite": { "min": LIMITS_MAX_WRITE_MIN, "max": LIMITS_MAX_WRITE_MAX },
        "maxRunning": { "min": LIMITS_MAX_RUNNING_MIN, "max": LIMITS_MAX_RUNNING_MAX },
        "buildSlots": { "min": LIMITS_BUILD_SLOTS_MIN, "max": LIMITS_BUILD_SLOTS_MAX },
    })
}
pub fn get_limits_path_with_env(env: Option<&HashMap<String, String>>) -> PathBuf {
    let btree: BTreeMap<String, String> = env.map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_else(|| std::env::vars().collect());
    resolve_limits_file_path(&btree).unwrap_or_else(|| codinghub_project::test_guard::home_dir_path(env).join(".config/codinghub/limits.json"))
}
fn bounds_for(key: &str) -> Option<(i64, i64)> {
    match key {
        "maxWrite" => Some((LIMITS_MAX_WRITE_MIN, LIMITS_MAX_WRITE_MAX)),
        "maxRunning" => Some((LIMITS_MAX_RUNNING_MIN, LIMITS_MAX_RUNNING_MAX)),
        "buildSlots" => Some((LIMITS_BUILD_SLOTS_MIN, LIMITS_BUILD_SLOTS_MAX)),
        _ => None,
    }
}
fn parse_valid(m: &Map<String, Value>, k: &str, min: i64, max: i64, def: i64) -> i64 {
    m.get(k).and_then(Value::as_i64).filter(|v| (min..=max).contains(v)).unwrap_or(def)
}
pub fn read_limits(path: &Path) -> LimitsConfig {
    let Some(Value::Object(m)) = std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()) else { return default_limits(); };
    LimitsConfig {
        max_write: parse_valid(&m, "maxWrite", LIMITS_MAX_WRITE_MIN, LIMITS_MAX_WRITE_MAX, DEFAULT_MAX_WRITE),
        max_running: parse_valid(&m, "maxRunning", LIMITS_MAX_RUNNING_MIN, LIMITS_MAX_RUNNING_MAX, DEFAULT_MAX_RUNNING),
        build_slots: parse_valid(&m, "buildSlots", LIMITS_BUILD_SLOTS_MIN, LIMITS_BUILD_SLOTS_MAX, DEFAULT_BUILD_SLOTS),
    }
}
fn clamp_num(key: &str, value: &Value) -> Result<(i64, bool), CoreRpcError> {
    let (min, max) = bounds_for(key).ok_or_else(|| invalid_params(format!("未知配置键：{key}")))?;
    let Value::Number(n) = value else { return Err(invalid_params(format!("{key} 必须是有限数字"))); };
    if let Some(i) = n.as_i64() { let c = i.clamp(min, max); return Ok((c, c != i)); }
    if n.as_u64().is_some() { return Ok((max, true)); }
    let Some(f) = n.as_f64().filter(|f| f.is_finite()) else { return Err(invalid_params(format!("{key} 必须是有限数字"))); };
    let c = f.trunc().clamp(min as f64, max as f64) as i64;
    Ok((c, (c as f64) != f))
}
fn save_atomic(path: &Path, cfg: &LimitsConfig) -> Result<(), CoreRpcError> {
    let body = format!("{}\n", serde_json::to_string_pretty(cfg).map_err(|e| crate::error::internal(e.to_string()))?);
    atomic_write_0600(path, &body)
}
/// Derive the home dir from the limits file path: `<home>/.config/codinghub/limits.json`
/// walks up 3 parents; any other path uses its parent dir (keeps tempdir tests isolated).
fn home_from_limits_path(path: &Path) -> PathBuf {
    if path.ends_with(".config/codinghub/limits.json")
        && let Some(home) = path.ancestors().nth(3)
    {
        return home.to_path_buf();
    }
    path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf()
}
fn slice_unit(slots: i64) -> String {
    format!("[Unit]\nDescription=CodingHub builds (slots, capped)\n[Slice]\nMemoryMax={}G\nMemorySwapMax=0\nCPUQuota={}%\nCPUWeight=20\nTasksMax={}\n", slots * 5, slots * 400, slots * 512)
}
fn sync_slice(path: &Path, slots: i64) {
    let slice = home_from_limits_path(path).join(".config/systemd/user/app-chbuild.slice");
    let _ = atomic_write_0600(&slice, &slice_unit(slots));
    if codinghub_project::test_guard::is_isolated_runtime(None) { return; }
    let Some(bus) = std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("bus")) else { return; };
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let is_socket = std::fs::metadata(&bus).map(|m| m.file_type().is_socket()).unwrap_or(false);
        if is_socket {
            let _ = std::process::Command::new("timeout").args(["5s", "systemctl", "--user", "daemon-reload"]).status();
        }
    }
}
pub fn low_memory_warning(mem_total_kb: u64, slots: i64) -> Option<String> {
    if mem_total_kb == 0 { return None; }
    let reserve_kb = slots * 5 * 1024 * 1024;
    if (mem_total_kb as i64) - reserve_kb < 8 * 1024 * 1024 {
        Some(format!(
            "主机内存偏低：MemTotal {} MiB，buildSlots={} 需预留 {} MiB，剩余低于 8 GiB 安全线，建议降低 buildSlots 或增加内存",
            mem_total_kb / 1024, slots, reserve_kb / 1024
        ))
    } else {
        None
    }
}
fn mem_total_kb() -> u64 {
    std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse().ok())
    }).unwrap_or(0)
}
pub fn write_limits(path: &Path, raw: &Value) -> Result<(LimitsConfig, Vec<String>), CoreRpcError> {
    let Some(obj) = raw.as_object() else { return Err(invalid_params("请求体必须是 JSON 对象")); };
    if let Some(rv) = obj.get("reset") {
        let Some(reset) = rv.as_bool() else { return Err(invalid_params("reset 必须是布尔值")); };
        if reset {
            if obj.keys().any(|k| k != "reset" && k != "projectRoot") { return Err(invalid_params("reset=true 时不能附带其它字段")); }
            let d = default_limits(); save_atomic(path, &d)?; sync_slice(path, d.build_slots); return Ok((d, Vec::new()));
        }
    }
    let patch = match obj.get("limits") {
        Some(Value::Object(inner)) if obj.keys().all(|k| matches!(k.as_str(), "limits" | "reset" | "projectRoot")) => inner,
        Some(_) => return Err(invalid_params("limits 字段或顶层键非法")),
        None => obj,
    };
    let (mut next, mut clamped) = (read_limits(path), Vec::new());
    for (k, v) in patch {
        if obj.get("limits").is_none() && matches!(k.as_str(), "reset" | "projectRoot") { continue; }
        let (val, was) = clamp_num(k, v)?;
        if was { clamped.push(k.clone()); }
        match k.as_str() { "maxWrite" => next.max_write = val, "maxRunning" => next.max_running = val, _ => next.build_slots = val }
    }
    save_atomic(path, &next)?;
    sync_slice(path, next.build_slots);
    Ok((next, clamped))
}
fn build_result(path: &Path, limits: LimitsConfig, clamped: Vec<String>) -> LimitsGetResult {
    let mut extra = ExtraFields::new(); extra.insert("ranges".into(), limits_ranges_value());
    if let Some(w) = low_memory_warning(mem_total_kb(), limits.build_slots) {
        extra.insert("warnings".into(), json!([w]));
    }
    LimitsGetResult { ok: Some(true), limits: Some(limits), defaults: Some(default_limits()), clamped, path: Some(Some(path.to_string_lossy().into_owned())), extra }
}
pub fn limits_get_result(path: &Path) -> LimitsGetResult { build_result(path, read_limits(path), Vec::new()) }
pub fn limits_set_raw(path: &Path, params: &Value) -> Result<LimitsGetResult, CoreRpcError> { let (l, c) = write_limits(path, params)?; Ok(build_result(path, l, c)) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn fallback_clamp_hot_reload_and_atomic_failure_preserves_old_file() {
        let home = tempfile::tempdir().unwrap();
        let (cfg, path) = (home.path().join(".config/codinghub"), home.path().join(".config/codinghub/limits.json"));
        assert_eq!(read_limits(&path), default_limits());
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(&path, "{bad").unwrap(); assert_eq!(read_limits(&path), default_limits());
        std::fs::write(&path, r#"{"maxWrite":0,"maxRunning":99,"buildSlots":-1}"#).unwrap(); assert_eq!(read_limits(&path), default_limits());
        let res = limits_set_raw(&path, &json!({ "maxWrite": 99, "maxRunning": 0, "buildSlots": -2 })).unwrap();
        assert_eq!(res.limits, Some(LimitsConfig { max_write: 6, max_running: 1, build_slots: 1 }));
        let mut clamped = res.clamped.clone(); clamped.sort();
        assert_eq!(clamped, ["buildSlots", "maxRunning", "maxWrite"]);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let eff = codinghub_subcli::jobs::resolve_effective_limits(&Default::default(), &BTreeMap::from([("HOME".into(), home.path().to_string_lossy().into_owned())]));
        assert_eq!((eff.max_write, eff.max_running, eff.from_limits_file), (6, 1, true));
        assert_eq!(limits_set_raw(&path, &json!({ "reset": true })).unwrap().limits, Some(default_limits()));
        write_limits(&path, &json!({ "maxWrite": 3, "maxRunning": 8, "buildSlots": 2 })).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(write_limits(&path, &json!({ "unknown": 1 })).unwrap_err().code, "INVALID_PARAMS");
        assert_eq!(write_limits(&path, &json!({ "maxWrite": "4" })).unwrap_err().code, "INVALID_PARAMS");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = write_limits(&path, &json!({ "maxWrite": 5 }));
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.is_err() && std::fs::read(&path).unwrap() == before);
        let dir_target = home.path().join("dir-target"); std::fs::create_dir(&dir_target).unwrap();
        assert!(write_limits(&dir_target, &json!({ "maxWrite": 4 })).is_err());
        assert!(!std::fs::read_dir(home.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains(".tmp-")));
    }

    #[test]
    fn slice_sync_slots_and_low_memory_warning() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".config/codinghub/limits.json");
        let slice = home.path().join(".config/systemd/user/app-chbuild.slice");
        for slots in [1i64, 2, 3] {
            write_limits(&path, &json!({ "buildSlots": slots })).unwrap();
            assert_eq!(std::fs::read_to_string(&slice).unwrap(), slice_unit(slots));
            assert_eq!(std::fs::metadata(&slice).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(slice_unit(2), "[Unit]\nDescription=CodingHub builds (slots, capped)\n[Slice]\nMemoryMax=10G\nMemorySwapMax=0\nCPUQuota=800%\nCPUWeight=20\nTasksMax=1024\n");
        write_limits(&path, &json!({ "reset": true })).unwrap();
        assert_eq!(std::fs::read_to_string(&slice).unwrap(), slice_unit(DEFAULT_BUILD_SLOTS));
        assert!(low_memory_warning(0, 3).is_none());
        assert!(low_memory_warning(32 * 1024 * 1024, 3).is_none());
        assert!(low_memory_warning(8 * 1024 * 1024, 1).is_some());
        assert!(low_memory_warning(12 * 1024 * 1024, 3).is_some());
        assert!(low_memory_warning(6 * 1024 * 1024, 0).is_some());
    }
}
