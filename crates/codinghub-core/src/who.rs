use crate::herdr_adapter::{
    compute_effective_state, probe_project_watch_and_subcli, NormalizedTerminal,
};
use crate::registry::{parse_roster_file, read_seat_runtime_map};
use crate::CoreRpcError;
use codinghub_engines::{engine_uses_watch_idle_correction, find_engine_capability, EngineCapability};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoMemberView {
    pub role: String,
    pub name: String,
    pub position: String,
    pub engine: Option<String>,
    #[serde(rename = "hcTerm")]
    pub hc_term: Option<String>,
    #[serde(rename = "nativeId")]
    pub native_id: Option<String>,
    pub home: Option<String>,
    pub space: Option<String>,
    #[serde(rename = "runOwner")]
    pub run_owner: String,
    pub status: Option<String>,
    pub note: String,
    /// Matched `work/runtime/seat-runtime.json` snapshot (or `null` when missing/mismatched).
    pub runtime: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoListResult {
    #[serde(rename = "projectRoot")]
    pub project_root: String,
    pub via: String,
    pub mode: String,
    #[serde(rename = "fullAccess")]
    pub full_access: bool,
    #[serde(rename = "verifierMode")]
    pub verifier_mode: String,
    pub members: Vec<WhoMemberView>,
    #[serde(rename = "liveByTerm")]
    pub live_by_term: HashMap<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn normalize_native_id(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s == "—" || s == "-" || s == "–" {
        None
    } else {
        Some(s.to_string())
    }
}

fn normalize_scalar(val: Option<&Value>) -> Value {
    match val {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Value::Null
            } else {
                Value::String(trimmed.to_string())
            }
        }
        Some(Value::Number(n)) => Value::String(n.to_string()),
        _ => Value::Null,
    }
}

fn match_seat_runtime(
    runtime_map: &HashMap<String, Value>,
    seat_name: &str,
    native_id: Option<&str>,
) -> Option<Value> {
    let entry = runtime_map.get(seat_name)?;
    if !entry.is_object() {
        return None;
    }
    let expected_nid = normalize_native_id(native_id);
    let raw_entry_nid = entry
        .get("nativeId")
        .or_else(|| entry.get("native_id"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
    let entry_nid = normalize_native_id(raw_entry_nid.as_deref());
    // Strict nativeId equality prevents stale cross-session mix-up.
    if entry_nid != expected_nid {
        return None;
    }
    Some(json!({
        "model": normalize_scalar(entry.get("model")),
        "effort": normalize_scalar(entry.get("effort")),
        "readAt": normalize_scalar(entry.get("readAt")),
        "nativeId": entry_nid,
    }))
}

pub fn build_who_list(
    project_root: &Path,
    via: &str,
    live_terminals: &[NormalizedTerminal],
    proc_root: &Path,
    catalog: &BTreeMap<String, EngineCapability>,
    seat_states: Option<&HashMap<String, crate::seat_state::SeatStateRecord>>,
) -> Result<WhoListResult, CoreRpcError> {
    let roster = parse_roster_file(project_root, "S")
        .map_err(|e| CoreRpcError::new("PROJECT_NOT_FOUND", format!("读取名册失败: {e}"), 3))?;
    let runtime_map = read_seat_runtime_map(project_root);

    let mut live_by_term = HashMap::new();
    let mut warnings = Vec::new();
    let mut members = Vec::with_capacity(roster.members.len());
    for m in roster.members {
        let seat_key = if !m.name.trim().is_empty() {
            m.name.as_str()
        } else {
            m.role.as_str()
        };
        if m.role != "human"
            && (m.runtime.is_empty() || m.runtime == "local")
            && let Some(eng) = m.engine.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "—")
            && let Some(cap) = find_engine_capability(eng, catalog)
            && !cap.seat
        {
            warnings.push(format!(
                "⚠ 席位 \"{seat_key}\" 使用引擎 \"{eng}\"，不能作为正式席位（缺少专属投递通道，按 D-141 无法投信；请迁移至正席引擎）"
            ));
        }
        let seat_runtime = match_seat_runtime(&runtime_map, seat_key, m.native_id.as_deref());
        if m.role != "human"
            && let Some(hc_term) = m
                .hc_term
                .as_deref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && *s != "—" && *s != "-")
            && let Some(term) = crate::herdr_adapter::find_terminal_by_id(live_terminals, hc_term)
        {
            let seat_rec = seat_states.and_then(|map| {
                term.address
                    .as_deref()
                    .and_then(|addr| map.get(addr))
                    .or_else(|| map.get(hc_term))
            });
            let effective_state = if let Some(rec) = seat_rec
                && rec.state != "unknown"
            {
                rec.state.clone()
            } else {
                let probe = probe_project_watch_and_subcli(project_root, seat_key, proc_root);
                let status_app = term
                    .status
                    .as_ref()
                    .and_then(|s| s.get("app"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let member_engine = m
                    .engine
                    .as_deref()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let watch_idle_correction = status_app
                    .map(|app| engine_uses_watch_idle_correction(app, catalog))
                    .unwrap_or(false)
                    || member_engine
                        .map(|eng| engine_uses_watch_idle_correction(eng, catalog))
                        .unwrap_or(false);
                compute_effective_state(
                    term,
                    probe.watch_armed,
                    probe.watch_idle,
                    probe.running_subclis,
                    watch_idle_correction,
                )
                .to_string()
            };
            live_by_term.insert(
                hc_term.to_string(),
                json!({
                    "state": term.state,
                    "status": term.status,
                    "effectiveState": effective_state,
                }),
            );
        }
        members.push(WhoMemberView {
            role: m.role,
            name: m.name,
            position: m.position,
            engine: m.engine,
            hc_term: m.hc_term,
            native_id: m.native_id,
            home: m.home,
            space: m.space,
            run_owner: m.runtime,
            status: m.status,
            note: m.note,
            runtime: seat_runtime,
        });
    }

    Ok(WhoListResult {
        project_root: project_root.to_string_lossy().into_owned(),
        via: via.to_string(),
        mode: roster.mode,
        full_access: roster.full_access,
        verifier_mode: roster.verifier_mode,
        members,
        live_by_term,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herdr_adapter::normalize_terminal;
    use codinghub_engines::load_engine_capabilities;

    #[test]
    fn who_list_runtime_is_seat_runtime_object_or_null() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ledger")).unwrap();
        std::fs::create_dir_all(dir.path().join("work/runtime")).unwrap();
        std::fs::write(
            dir.path().join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | — |\n| leader | leader | claude | t1 | nid-1 | local | 在线 | — |\n| dev-a | dev | codex | t2 | nid-2 | local | 在线 | — |\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("work/runtime/seat-runtime.json"),
            r#"{"members":{"leader":{"model":"opus","effort":"high","readAt":"2026-12-23","nativeId":"nid-1"},"dev-a":{"model":"gpt","nativeId":"stale-id"}}}"#,
        )
        .unwrap();

        let catalog = load_engine_capabilities(None);
        let live = vec![normalize_terminal(&json!({
            "address": "t1",
            "name": "leader",
            "state": "live",
            "status": { "state": "idle", "app": "claude" }
        }))];
        let res = build_who_list(
            dir.path(),
            "explicit",
            &live,
            Path::new("/nonexistent"),
            &catalog,
            None,
        )
        .unwrap();
        assert_eq!(res.via, "explicit");
        let leader = res.members.iter().find(|m| m.name == "leader").unwrap();
        assert_eq!(leader.runtime.as_ref().unwrap()["model"], json!("opus"));
        let dev = res.members.iter().find(|m| m.name == "dev-a").unwrap();
        assert!(dev.runtime.is_none(), "mismatched nativeId must yield null runtime");
        let t1 = res.live_by_term.get("t1").expect("t1 in liveByTerm");
        assert_eq!(t1["state"], json!("live"));
        assert_eq!(t1["effectiveState"], json!("idle"));
        assert!(t1.get("raw").is_none());
    }

    #[test]
    fn i539_who_list_warns_legacy_kimi_seat_without_crashing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ledger")).unwrap();
        std::fs::write(
            dir.path().join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t1 | nid-1 | local | 在线 | — |\n| dev-k | supervisor | kimi | t2 | nid-2 | local | 在线 | — |\n",
        ).unwrap();
        let catalog = load_engine_capabilities(None);
        let res = build_who_list(dir.path(), "explicit", &[], Path::new("/nonexistent"), &catalog, None).unwrap();
        assert_eq!(res.members.len(), 2);
        let v = serde_json::to_value(&res).unwrap();
        let warns = v["warnings"].as_array().expect("legacy kimi seat must emit warnings");
        assert!(warns.iter().any(|w| w.as_str().is_some_and(|s| s.contains("dev-k") && s.contains("kimi") && s.contains("D-141"))), "{warns:?}");
    }
}
