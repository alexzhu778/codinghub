use crate::spec::BUNDLED_ENGINES_JSON;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const CORE_PROTOCOL_VERSION: u32 = 1;

pub const CORE_CAPABILITIES: &[&str] = &[
    "mcp",
    "bridge-events",
    "idempotency",
    "engine-capabilities",
    "protocol-handshake",
    "seat.state.v1",
    "seat.events.v1",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineCapability {
    pub id: String,
    pub kind: String,
    pub seat: bool,
    pub hc_agent: Option<String>,
    pub aliases: Vec<String>,
    #[serde(skip)]
    pub hc_agent_aliases: Vec<String>,
    pub native_idle: bool,
    pub mail_channels: Vec<String>,
    pub hard_mail: bool,
    pub watch_idle_correction: bool,
    pub can_spawn_subcli: bool,
    pub can_be_subcli: bool,
    pub in_place_rotate: bool,
    pub session_resume: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineCapabilitySummary {
    pub seat: bool,
    pub native_idle: bool,
    pub hard_mail: bool,
    pub watch_idle_correction: bool,
    pub can_spawn_subcli: bool,
    pub can_be_subcli: bool,
    pub in_place_rotate: bool,
    pub session_resume: bool,
}

fn string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| match item.as_str() {
                    Some(s) => s.to_string(),
                    None => item.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn derive_capability(id: String, spec: &Value) -> EngineCapability {
    let aliases = string_vec(spec.get("aliases"));
    let hc_agent_aliases = string_vec(spec.get("hcAgentAliases"));
    let channels = spec
        .get("mail")
        .and_then(|m| m.get("channels"))
        .and_then(Value::as_array);
    let mail_channels: Vec<String> = channels
        .map(|arr| {
            arr.iter()
                .map(|item| match item.as_str() {
                    Some(s) => s.to_string(),
                    None => item.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let hard_mail = mail_channels.iter().any(|ch| ch != "pty");
    let watch_idle_correction = mail_channels.iter().any(|ch| ch == "watch");
    let native_idle = spec
        .get("input")
        .and_then(|i| i.get("status"))
        .and_then(|s| s.get("source"))
        .and_then(Value::as_str)
        == Some("herdr-7501");

    EngineCapability {
        id,
        kind: non_empty_str(spec.get("kind")).unwrap_or_else(|| "unknown".to_string()),
        seat: spec.get("seat").and_then(Value::as_bool).unwrap_or(false),
        hc_agent: non_empty_str(spec.get("hcAgent")),
        aliases,
        hc_agent_aliases,
        native_idle,
        mail_channels,
        hard_mail,
        watch_idle_correction,
        can_spawn_subcli: spec
            .get("subcli")
            .and_then(|s| s.get("canSpawn"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        can_be_subcli: spec
            .get("subcli")
            .and_then(|s| s.get("canBeSubcli"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        in_place_rotate: spec
            .get("rotate")
            .and_then(|r| r.get("supportsInPlaceNew"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        session_resume: spec
            .get("resumeCmd")
            .map(|v| !v.is_null())
            .unwrap_or(false),
    }
}

pub fn build_catalog(parsed: &Value) -> BTreeMap<String, EngineCapability> {
    let Some(root) = parsed.as_object() else {
        return BTreeMap::new();
    };
    let source = root
        .get("engines")
        .and_then(Value::as_object)
        .unwrap_or(root);
    let mut catalog = BTreeMap::new();
    for (raw_id, spec) in source {
        if !spec.is_object() {
            continue;
        }
        catalog.insert(raw_id.clone(), derive_capability(raw_id.clone(), spec));
    }
    catalog
}

/// Load engine capabilities from `engines_json_path`, or from `BUNDLED_ENGINES_JSON` when `None`.
/// Mirrors `core/l2/capabilities.mjs`: any read/parse error degrades to an empty catalog.
pub fn load_engine_capabilities(
    engines_json_path: Option<&Path>,
) -> BTreeMap<String, EngineCapability> {
    let text = match engines_json_path {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(_) => return BTreeMap::new(),
        },
        None => BUNDLED_ENGINES_JSON.to_string(),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(parsed) => build_catalog(&parsed),
        Err(_) => BTreeMap::new(),
    }
}

/// Case-insensitive lookup by engine `id`, `hcAgent`, `aliases`, or `hcAgentAliases`.
pub fn find_engine_capability<'a>(
    name_or_app: &str,
    catalog: &'a BTreeMap<String, EngineCapability>,
) -> Option<&'a EngineCapability> {
    let wanted = name_or_app.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    catalog.values().find(|cap| {
        if cap.id.trim().eq_ignore_ascii_case(&wanted) {
            return true;
        }
        if let Some(hc) = cap.hc_agent.as_deref() {
            if hc.trim().eq_ignore_ascii_case(&wanted) {
                return true;
            }
        }
        if cap
            .aliases
            .iter()
            .any(|a| a.trim().eq_ignore_ascii_case(&wanted))
        {
            return true;
        }
        cap.hc_agent_aliases
            .iter()
            .any(|a| a.trim().eq_ignore_ascii_case(&wanted))
    })
}

pub fn engine_uses_watch_idle_correction(
    name_or_app: &str,
    catalog: &BTreeMap<String, EngineCapability>,
) -> bool {
    find_engine_capability(name_or_app, catalog)
        .map(|cap| cap.watch_idle_correction)
        .unwrap_or(false)
}

pub fn build_engine_capabilities_summary(
    catalog: &BTreeMap<String, EngineCapability>,
) -> BTreeMap<String, EngineCapabilitySummary> {
    catalog
        .iter()
        .map(|(id, cap)| {
            (
                id.clone(),
                EngineCapabilitySummary {
                    seat: cap.seat,
                    native_idle: cap.native_idle,
                    hard_mail: cap.hard_mail,
                    watch_idle_correction: cap.watch_idle_correction,
                    can_spawn_subcli: cap.can_spawn_subcli,
                    can_be_subcli: cap.can_be_subcli,
                    in_place_rotate: cap.in_place_rotate,
                    session_resume: cap.session_resume,
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalog_matches_expected_capabilities() {
        let catalog = load_engine_capabilities(None);
        for engine in ["claude", "codex", "agy", "pi", "omp", "opencode"] {
            assert!(catalog.contains_key(engine), "missing engine {engine}");
        }
        assert!(engine_uses_watch_idle_correction("agy", &catalog));
        assert!(engine_uses_watch_idle_correction("omp", &catalog));
        assert!(!engine_uses_watch_idle_correction("claude", &catalog));
        assert!(!engine_uses_watch_idle_correction("codex", &catalog));

        let claude = find_engine_capability("claude-code", &catalog).expect("claude-code lookup");
        assert_eq!(claude.id, "claude");
        assert!(claude.native_idle);
        assert!(claude.hard_mail);
        assert!(claude.can_spawn_subcli);

        let summary = build_engine_capabilities_summary(&catalog);
        assert_eq!(summary.len(), catalog.len());
        assert!(summary["agy"].watch_idle_correction);
    }

    #[test]
    fn corrupt_override_degrades_to_empty_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("engines.json");
        std::fs::write(&bad, "{not valid json").unwrap();
        assert!(load_engine_capabilities(Some(&bad)).is_empty());
    }

    #[test]
    fn engine_lookup_handles_case_whitespace_and_unknown_names() {
        let catalog = load_engine_capabilities(None);
        assert_eq!(
            find_engine_capability("CLAUDE", &catalog).map(|c| c.id.as_str()),
            Some("claude")
        );
        assert_eq!(
            find_engine_capability("  Claude-Code \n", &catalog).map(|c| c.id.as_str()),
            Some("claude")
        );
        assert_eq!(
            find_engine_capability("  AgY\t", &catalog).map(|c| c.id.as_str()),
            Some("agy")
        );
        assert_eq!(
            find_engine_capability("CoDeX", &catalog).map(|c| c.id.as_str()),
            Some("codex")
        );
        assert!(engine_uses_watch_idle_correction("  AGY ", &catalog));
        assert!(engine_uses_watch_idle_correction("Antigravity", &catalog));
        assert!(!engine_uses_watch_idle_correction("  CLAUDE ", &catalog));
        assert!(find_engine_capability("nonexistent-engine", &catalog).is_none());
        assert!(find_engine_capability("", &catalog).is_none());
        assert!(find_engine_capability("   ", &catalog).is_none());
        assert!(!engine_uses_watch_idle_correction("nonexistent-engine", &catalog));
    }
}
