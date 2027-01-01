use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub dir: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub time: Option<String>,
    #[serde(default, rename = "registeredAt")]
    pub registered_at: Option<String>,
    #[serde(default, rename = "updatedAt")]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryData {
    pub version: u32,
    pub projects: Vec<RegistryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RosterMember {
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
    #[serde(default = "default_runtime")]
    pub runtime: String,
    pub status: Option<String>,
    pub note: String,
}

fn default_runtime() -> String {
    "local".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubcliRow {
    pub name: String,
    #[serde(rename = "parentName")]
    pub parent_name: String,
    #[serde(rename = "parentTerm")]
    pub parent_term: String,
    pub cli: String,
    pub model: String,
    pub effort: String,
    pub status: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeatEnvRow {
    pub name: String,
    pub engine: String,
    #[serde(rename = "nativeId")]
    pub native_id: String,
    #[serde(rename = "accountHome")]
    pub account_home: Option<String>,
    #[serde(rename = "instanceDir")]
    pub instance_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSeed {
    pub mode: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubcliConfig {
    #[serde(rename = "maxRunning")]
    pub max_running: u32,
    #[serde(rename = "timeoutMinutes")]
    pub timeout_minutes: u32,
    #[serde(rename = "stallMinutes")]
    pub stall_minutes: u32,
    #[serde(rename = "maxAttempts")]
    pub max_attempts: u32,
    #[serde(
        rename = "rateLimitWaitSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub rate_limit_wait_seconds: Option<u32>,
    #[serde(rename = "maxWrite")]
    pub max_write: u32,
    #[serde(rename = "gcDays")]
    pub gc_days: u32,
    #[serde(rename = "worktreeSeed")]
    pub worktree_seed: Vec<WorktreeSeed>,
    #[serde(rename = "worktreeSetup", skip_serializing_if = "Option::is_none")]
    pub worktree_setup: Option<String>,
    #[serde(rename = "worktreeTeardown", skip_serializing_if = "Option::is_none")]
    pub worktree_teardown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl Default for SubcliConfig {
    fn default() -> Self {
        Self {
            max_running: 4,
            timeout_minutes: 60,
            stall_minutes: 10,
            max_attempts: 3,
            rate_limit_wait_seconds: None,
            max_write: 3,
            gc_days: 3,
            worktree_seed: Vec::new(),
            worktree_setup: None,
            worktree_teardown: None,
            backend: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRoster {
    pub mode: String,
    #[serde(rename = "fullAccess")]
    pub full_access: bool,
    #[serde(rename = "verifierMode")]
    pub verifier_mode: String,
    pub members: Vec<RosterMember>,
    #[serde(rename = "subcliConfig")]
    pub subcli_config: SubcliConfig,
    pub subclis: Vec<SubcliRow>,
    #[serde(rename = "seatEnvs")]
    pub seat_envs: Vec<SeatEnvRow>,
}

pub fn get_registry_path(env: &HashMap<String, String>) -> PathBuf {
    codinghub_project::test_guard::effective_registry_path(Some(env))
}

pub fn safe_realpath(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn normalize_dir_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains("[object ") {
        return None;
    }
    let p = Path::new(trimmed);
    if !p.is_absolute() {
        return None;
    }
    Some(p.to_string_lossy().into_owned())
}

pub fn read_registry(registry_path: &Path) -> RegistryData {
    let empty = RegistryData {
        version: 2,
        projects: Vec::new(),
    };
    let text = match std::fs::read_to_string(registry_path) {
        Ok(t) => t,
        Err(_) => return empty,
    };
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return empty,
    };
    let list = match parsed.get("projects").and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return empty,
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(dir_raw) = obj.get("dir").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(dir) = normalize_dir_str(dir_raw) else {
            continue;
        };
        if !seen.insert(dir.clone()) {
            continue;
        }
        let mode = obj
            .get("mode")
            .and_then(|v| v.as_str())
            .filter(|m| *m == "S" || *m == "M")
            .map(ToString::to_string);
        let time = obj
            .get("time")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let registered_at = obj
            .get("registeredAt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let updated_at = obj
            .get("updatedAt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        out.push(RegistryEntry {
            dir,
            mode,
            time,
            registered_at,
            updated_at,
        });
    }
    RegistryData {
        version: 2,
        projects: out,
    }
}

fn load_isolated_registry(env: &HashMap<String, String>) -> Option<(PathBuf, bool)> {
    let reg_path = get_registry_path(env);
    let isolated = codinghub_project::test_guard::is_isolated_runtime_with_env(env);
    if isolated
        && codinghub_project::test_guard::is_real_registry_path_with_env(&reg_path, env).is_some()
    {
        tracing::error!(target: "codinghub_core::registry", registry = %reg_path.display(), "isolated runtime refuses to load host real registry");
        return None;
    }
    Some((reg_path, isolated))
}

fn keeps_registry_dir(p: &Path, env: &HashMap<String, String>, isolated: bool) -> bool {
    if !isolated {
        return true;
    }
    let Some(hit) = codinghub_project::test_guard::is_real_registered_root_with_env(p, env) else {
        return true;
    };
    tracing::error!(target: "codinghub_core::registry", path = %p.display(), hit = %hit.display(), "isolated runtime drops host real registered project");
    false
}

/// Read ONLY `projects.json` (used by `project.resolve`; corrupt JSON degrades to empty
/// and MUST NOT fall back to `workspaces.json`, matching `core/l2/resolver.mjs:396-443`).
pub fn list_projects_only_dirs(env: &HashMap<String, String>) -> Vec<PathBuf> {
    let Some((reg_path, isolated)) = load_isolated_registry(env) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for entry in read_registry(&reg_path).projects {
        let p = PathBuf::from(&entry.dir);
        let key = safe_realpath(&p);
        if seen.insert(key) && keeps_registry_dir(&p, env, isolated) {
            dirs.push(p);
        }
    }
    dirs
}

/// Read both `projects.json` and sibling `workspaces.json` (same directory as `projects.json`
/// so `CODINGHUB_PROJECTS_FILE` isolates both, per `G-037`). Used for `seat_state` scanning.
/// Corrupted JSON degrades to empty.
pub fn list_registered_project_dirs(env: &HashMap<String, String>) -> Vec<PathBuf> {
    let Some((reg_path, isolated)) = load_isolated_registry(env) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    let keeps = |p: &PathBuf| keeps_registry_dir(p, env, isolated);

    for entry in read_registry(&reg_path).projects {
        let p = PathBuf::from(&entry.dir);
        let key = safe_realpath(&p);
        if seen.insert(key) && keeps(&p) {
            dirs.push(p);
        }
    }

    if let Some(parent) = reg_path.parent() {
        let ws_path = parent.join("workspaces.json");
        if let Ok(text) = std::fs::read_to_string(&ws_path)
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
        {
            let arr = parsed
                .get("workspaces")
                .and_then(|v| v.as_array())
                .or_else(|| parsed.as_array());
            if let Some(list) = arr {
                for item in list {
                    let dir_opt = item
                        .as_str()
                        .or_else(|| item.get("dir").and_then(|v| v.as_str()))
                        .or_else(|| item.get("root").and_then(|v| v.as_str()))
                        .or_else(|| item.get("path").and_then(|v| v.as_str()));
                    if let Some(dir_raw) = dir_opt
                        && let Some(dir) = normalize_dir_str(dir_raw)
                    {
                        let p = PathBuf::from(&dir);
                        let key = safe_realpath(&p);
                        if seen.insert(key) && keeps(&p) {
                            dirs.push(p);
                        }
                    }
                }
            }
        }
    }

    dirs
}

pub fn has_roster(dir: &Path) -> bool {
    dir.join("ledger").join("roster.md").is_file()
}

pub fn is_registered_dir(dir: &Path, env: &HashMap<String, String>) -> bool {
    let target = safe_realpath(dir);
    list_registered_project_dirs(env)
        .into_iter()
        .any(|d| safe_realpath(&d) == target)
}

pub fn is_projects_registered_dir(dir: &Path, env: &HashMap<String, String>) -> bool {
    let target = safe_realpath(dir);
    list_projects_only_dirs(env)
        .into_iter()
        .any(|d| safe_realpath(&d) == target)
}

pub fn read_seat_runtime_map(project_root: &Path) -> HashMap<String, Value> {
    let path = project_root
        .join("work")
        .join("runtime")
        .join("seat-runtime.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    if let Some(Value::Object(members)) = map.get("members") {
        return members.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    }
    if let Some(Value::Object(seats)) = map.get("seats") {
        return seats.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    }
    map.into_iter().collect()
}

fn empty_placeholder_to_none(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s == "—" || s == "-" {
        None
    } else {
        Some(s.to_string())
    }
}

pub fn expand_tilde(raw: &str, home_dir: Option<&Path>) -> Option<String> {
    let s = empty_placeholder_to_none(raw)?;
    let home = home_dir
        .map(|p| p.to_string_lossy().trim_end_matches('/').to_string())
        .unwrap_or_default();
    if s == "~" {
        return Some(if home.is_empty() { s } else { home });
    }
    if let Some(rest) = s.strip_prefix("~/") {
        if home.is_empty() {
            return Some(s);
        }
        return Some(format!("{home}/{rest}"));
    }
    Some(s)
}

pub fn parse_roster_content(
    text: &str,
    default_mode: &str,
    home_dir: Option<&Path>,
) -> ParsedRoster {
    // C1445 §一: this crate's former duplicate markdown-table parser
    // matched `codinghub_project::roster::parse_roster_content`
    // field-by-field on both real rosters (codinghub + demo-project), so
    // delegate to the shared parser. The public signature and types
    // (incl. serde renames) are preserved: `default_mode` folds exactly
    // as before (`"M"` stays `"M"`, anything else is `"S"`), and
    // `home_dir` is threaded through `ParseRosterOptions`.
    let normalized_default_mode = if default_mode == "M" { "M" } else { "S" };
    let opts = codinghub_project::roster::ParseRosterOptions {
        include_human: true,
        require_engine: false,
        default_mode: Some(normalized_default_mode.to_string()),
        strip_parens: false,
        include_role_defs: false,
        home_dir: home_dir.map(Path::to_path_buf),
        known_engines: None,
    };
    // Explicit-env core of `parse_roster_content`: when `home_dir` is
    // unset the shared parser must not fall back to the process
    // `$HOME` (this function's `None` preserved `~` literally). An
    // empty env map yields exactly that, while a set `opts.home_dir`
    // still wins over the env.
    let parsed =
        codinghub_project::roster::parse_roster_content_with_env(text, &opts, &HashMap::new());
    let codinghub_project::roster::Roster {
        mode,
        full_access,
        verifier_mode,
        members,
        role_defs: _,
        subcli_config: project_config,
        subclis,
        seat_envs,
    } = parsed;
    let codinghub_project::roster::SubcliConfig {
        max_running,
        timeout_minutes,
        stall_minutes,
        max_attempts,
        rate_limit_wait_seconds,
        max_write,
        gc_days,
        worktree_seed,
        worktree_setup,
        worktree_teardown,
        backend,
    } = project_config;
    ParsedRoster {
        mode: mode.unwrap_or_else(|| normalized_default_mode.to_string()),
        full_access,
        verifier_mode,
        members: members
            .into_iter()
            .map(|m| RosterMember {
                role: m.role,
                name: m.name,
                position: m.position,
                engine: m.engine,
                hc_term: m.hc_term,
                native_id: m.native_id,
                home: m.home,
                space: m.space,
                runtime: m.runtime,
                status: m.status,
                note: m.note,
            })
            .collect(),
        subcli_config: SubcliConfig {
            max_running,
            timeout_minutes,
            stall_minutes,
            max_attempts,
            rate_limit_wait_seconds,
            max_write,
            gc_days,
            worktree_seed: worktree_seed
                .into_iter()
                .map(|s| WorktreeSeed {
                    mode: s.mode,
                    path: s.path,
                })
                .collect(),
            worktree_setup,
            worktree_teardown,
            backend,
        },
        subclis: subclis
            .into_iter()
            .map(|r| SubcliRow {
                name: r.name,
                parent_name: r.parent_name,
                parent_term: r.parent_term,
                cli: r.cli,
                model: r.model,
                effort: r.effort,
                status: r.status,
                note: r.note,
            })
            .collect(),
        seat_envs: seat_envs
            .into_iter()
            .map(|s| SeatEnvRow {
                name: s.name,
                engine: s.engine,
                native_id: s.native_id,
                account_home: s.account_home,
                instance_dir: s.instance_dir,
            })
            .collect(),
    }
}

pub fn parse_roster_file(project_root: &Path, default_mode: &str) -> Result<ParsedRoster, String> {
    let path = project_root.join("ledger").join("roster.md");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取 roster.md 失败 ({}): {e}", path.display()))?;
    let home = crate::real_os_home_dir();
    Ok(parse_roster_content(&text, default_mode, home.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v35_roster_with_members_and_subcli() {
        let md = r#"# 名册
mode: M
full_access: true

<!-- 注释里的假成员
| ghost | leader | claude | t99 | — | online | — |
-->

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| human | human | — | — | — | — | — | — |
| leader | leader | claude | t1 | sid-1 | local | 🟢 | 主管 |
| ext-supervisor | supervisor | gemini | — | — | external | 🟡 | 外部 |

## subcli
max_running: 6
backend: herdr
| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| sub1 | leader | t1 | pi | claude | high | active | test |
"#;
        let parsed = parse_roster_content(md, "S", None);
        assert_eq!(parsed.mode, "M");
        assert_eq!(parsed.verifier_mode, "leader");
        assert_eq!(parsed.members.len(), 3);
        assert_eq!(parsed.members[1].name, "leader");
        assert_eq!(parsed.members[1].hc_term.as_deref(), Some("t1"));
        assert_eq!(parsed.members[2].runtime, "external");
        assert_eq!(parsed.subcli_config.max_running, 6);
        assert_eq!(parsed.subcli_config.backend.as_deref(), Some("herdr"));
        assert_eq!(parsed.subclis.len(), 1);
    }

    #[test]
    fn isolated_runtime_drops_host_real_roots_and_keeps_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let host_registry = dir.path().join("host-projects.json");
        let iso_registry = dir.path().join("iso-projects.json");
        let real_root = dir.path().join("real-proj");
        let fixture = dir.path().join("fixture");
        std::fs::create_dir_all(&real_root).unwrap();
        std::fs::create_dir_all(&fixture).unwrap();
        std::fs::write(
            &host_registry,
            serde_json::json!({"projects":[{"dir": real_root.to_string_lossy()}]}).to_string(),
        )
        .unwrap();
        std::fs::write(
            &iso_registry,
            serde_json::json!({"projects":[
                {"dir": real_root.to_string_lossy()},
                {"dir": fixture.to_string_lossy()}
            ]})
            .to_string(),
        )
        .unwrap();
        let host_reg = host_registry.to_string_lossy().to_string();
        let iso_reg = iso_registry.to_string_lossy().to_string();

        let iso_env: HashMap<String, String> = [
            ("HOME".to_string(), "/tmp/c1786-registry-fake-home".to_string()),
            ("CODINGHUB_PROJECTS_FILE".to_string(), iso_reg.clone()),
            ("CODINGHUB_TEST_REAL_REGISTRY".to_string(), host_reg.clone()),
        ]
        .into_iter()
        .collect();
        let got = list_registered_project_dirs(&iso_env);
        assert_eq!(got, vec![fixture.clone()], "only fixture survives isolation");

        let mut host_env = iso_env.clone();
        host_env.insert("CODINGHUB_PROJECTS_FILE".to_string(), host_reg.clone());
        assert!(
            list_registered_project_dirs(&host_env).is_empty(),
            "host real registry refused in isolation"
        );

        let mut plain_env = iso_env.clone();
        plain_env.insert("CODINGHUB_TEST_GUARD_DISABLE".to_string(), "1".to_string());
        let all = list_registered_project_dirs(&plain_env);
        assert!(all.contains(&real_root), "non-isolated keeps real root: {all:?}");
        assert!(all.contains(&fixture), "non-isolated keeps fixture: {all:?}");
    }

    #[test]
    fn corrupted_registry_json_degrades_to_empty() {
        let dir = tempfile::tempdir().unwrap();
        let reg = dir.path().join("projects.json");
        std::fs::write(&reg, "{broken json").unwrap();
        let data = read_registry(&reg);
        assert!(data.projects.is_empty());
    }
}
