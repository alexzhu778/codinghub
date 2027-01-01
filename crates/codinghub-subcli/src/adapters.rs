//! Engine adapters: headless argv/env construction and JSONL event
//! parsing for the engines whose `[engine.subcli]` config in the
//! dynamically loaded `engines.json` allows them to run as a
//! subcli (`canBeSubcli == true`; today `opencode`/`pi`/`omp`).
//!
//! Specs are NEVER hardcoded: every lookup reads `engines.json`
//! through `codinghub_engines::load_raw_engines_json` (the same
//! single source the legacy `scripts/engines.mjs::buildSubcliArgv`
//! reads), so binary/templates/envPassthrough/errorPatterns follow
//! the installed config. Engines with `canBeSubcli != true`
//! (`claude`/`codex`/`agy`/…) are rejected by both
//! [`build_subcli_argv`] and [`parse_events`], exactly like the
//! legacy JS.
//!
//! Event parsing is pure data analysis — terminal state is never
//! inferred from process exit codes (legacy adapters.mjs contract).

#[path = "path_norm.rs"]
pub mod path_norm;

use crate::error::{SubcliError, SubcliResult};
use crate::policy::ResolvedPolicy;
use codinghub_rpc_types::common::ScalarValue;
use codinghub_rpc_types::subcli::SubcliUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Error-classification pattern sets (regex strings, case-insensitive).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ErrorPatterns {
    /// Rate-limit patterns.
    pub rate_limit: Vec<String>,
    /// Quota patterns.
    pub quota: Vec<String>,
    /// Config/auth patterns.
    pub config: Vec<String>,
}

/// One engine's subcli spec.
#[derive(Debug, Clone, PartialEq)]
pub struct SubcliSpec {
    /// Engine id.
    pub cli: String,
    /// Binary name.
    pub binary: String,
    /// Adapter kind (`opencode`/`pi`/`omp`/…).
    pub adapter: String,
    /// Whether this engine may spawn subcli (config `canSpawn`).
    pub can_spawn: bool,
    /// Whether this engine may be a roster subcli (config `canBeSubcli`).
    pub can_be_subcli: bool,
    /// Run-mode argv template (`{sessionId}` substituted on resume).
    pub run_template: Vec<String>,
    /// Resume-mode argv template.
    pub resume_template: Vec<String>,
    /// Model flag (default `--model`).
    pub model_flag: Option<String>,
    /// Effort flag (default `--thinking`).
    pub effort_flag: Option<String>,
    /// Effort format: `hashVariant` (opencode `model#effort`) or empty.
    pub effort_format: String,
    /// Agent-selection flag.
    pub agent_flag: Option<String>,
    /// Tools flag.
    pub tools_flag: Option<String>,
    /// Session-dir flag.
    pub session_dir_flag: Option<String>,
    /// Role-prompt flag.
    pub role_prompt_flag: Option<String>,
    /// Role -> agent name.
    pub agents: BTreeMap<String, String>,
    /// Allowed efforts (empty = no validation).
    pub efforts: Vec<String>,
    /// Fixed env entries.
    pub env: BTreeMap<String, String>,
    /// Env keys passthrough from the base environment.
    pub env_passthrough: Vec<String>,
    /// Role -> tools csv value.
    pub tools: BTreeMap<String, String>,
    /// Flags that disable native subagents (spawn-side engines).
    pub disable_native_subagent_flags: Vec<String>,
    /// Error pattern sets.
    pub error_patterns: ErrorPatterns,
}

/// Loads the raw `engines.json` value from the default resolution
/// chain (`codinghub_engines::load_raw_engines_json`: env override,
/// on-disk discovery, then the bundled copy).
pub fn load_default_engines_json() -> Option<Value> {
    codinghub_engines::load_raw_engines_json(None, None, None)
        .ok()
        .map(|(value, _path)| value)
}

/// Resolves the engines document for one build call: an explicit
/// parsed value wins, then an explicit path, then the default
/// dynamic load.
fn resolve_engines_value(
    explicit_value: Option<&Value>,
    explicit_path: Option<&Path>,
) -> SubcliResult<Value> {
    if let Some(value) = explicit_value {
        return Ok(value.clone());
    }
    if let Some(path) = explicit_path {
        let text = std::fs::read_to_string(path).map_err(|err| {
            SubcliError::io(format!(
                "读取 engines.json 失败（{}）: {err}",
                path.display()
            ))
        })?;
        let value: Value = serde_json::from_str(&text)?;
        if !value.is_object() {
            return Err(SubcliError::invalid_params(format!(
                "engines.json 不是 JSON 对象: {}",
                path.display()
            )));
        }
        return Ok(value);
    }
    load_default_engines_json().ok_or_else(|| {
        SubcliError::io("无法加载 engines.json（动态配置不可用）".to_string())
    })
}

fn json_str<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn json_bool(obj: &Value, key: &str) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn json_str_vec(obj: &Value, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Null => None,
                    other => Some(other.to_string()),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_str_map(obj: &Value, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(map) = obj.get(key).and_then(Value::as_object) {
        for (k, v) in map {
            match v {
                Value::String(s) => {
                    out.insert(k.clone(), s.clone());
                }
                Value::Null => {}
                other => {
                    out.insert(k.clone(), other.to_string());
                }
            }
        }
    }
    out
}

fn spec_from_subcli_value(engine_id: &str, engine: &Value, sc: &Value) -> SubcliSpec {
    let patterns = sc.get("errorPatterns");
    let pattern_vec = |key: &str| -> Vec<String> {
        patterns
            .and_then(|p| p.get(key))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let binary = json_str(engine, "binary")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(engine_id)
        .to_string();
    SubcliSpec {
        cli: engine_id.to_string(),
        binary,
        adapter: json_str(sc, "adapter")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(engine_id)
            .to_string(),
        can_spawn: json_bool(sc, "canSpawn"),
        can_be_subcli: json_bool(sc, "canBeSubcli"),
        run_template: json_str_vec(sc, "run"),
        resume_template: json_str_vec(sc, "resume"),
        model_flag: json_str(sc, "modelFlag").map(str::to_string),
        effort_flag: json_str(sc, "effortFlag").map(str::to_string),
        effort_format: json_str(sc, "effortFormat").unwrap_or("").to_string(),
        agent_flag: json_str(sc, "agentFlag").map(str::to_string),
        tools_flag: json_str(sc, "toolsFlag").map(str::to_string),
        session_dir_flag: json_str(sc, "sessionDirFlag").map(str::to_string),
        role_prompt_flag: json_str(sc, "rolePromptFlag").map(str::to_string),
        agents: json_str_map(sc, "agents"),
        efforts: json_str_vec(sc, "efforts"),
        env: json_str_map(sc, "env"),
        env_passthrough: json_str_vec(sc, "envPassthrough"),
        tools: json_str_map(sc, "tools"),
        disable_native_subagent_flags: json_str_vec(sc, "disableNativeSubagentFlags"),
        error_patterns: ErrorPatterns {
            rate_limit: {
                let mut v = pattern_vec("rateLimit");
                v.extend(pattern_vec("rate_limit"));
                v
            },
            quota: pattern_vec("quota"),
            config: pattern_vec("config"),
        },
    }
}

/// Extracts one engine's subcli spec from a loaded `engines.json`
/// document (`engines.<id>.subcli`), if present.
pub fn subcli_spec_from_engines(engines: &Value, cli: &str) -> Option<SubcliSpec> {
    let engine = engines.get("engines")?.get(cli)?;
    let sc = engine.get("subcli")?;
    if !sc.is_object() {
        return None;
    }
    Some(spec_from_subcli_value(cli, engine, sc))
}

/// Returns the subcli spec for an engine id, dynamically read from
/// `engines.json` on every call (no hardcoded engine table).
pub fn subcli_spec(cli: &str) -> Option<SubcliSpec> {
    let engines = load_default_engines_json()?;
    subcli_spec_from_engines(&engines, cli)
}

/// Engine ids whose config `canBeSubcli` is true (dynamic).
pub fn list_subcli_clis() -> Vec<String> {
    list_subcli_clis_from_engines(&load_default_engines_json())
}

/// [`list_subcli_clis`] over an explicitly loaded document.
pub fn list_subcli_clis_from_engines(engines: &Option<Value>) -> Vec<String> {
    let Some(engines) = engines else {
        return Vec::new();
    };
    let Some(map) = engines.get("engines").and_then(Value::as_object) else {
        return Vec::new();
    };
    map.iter()
        .filter(|(_, engine)| {
            engine
                .get("subcli")
                .is_some_and(|sc| json_bool(sc, "canBeSubcli"))
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Whether the engine may spawn subcli per config (`canSpawn`, dynamic).
pub fn can_spawn_subcli(cli: &str) -> bool {
    subcli_spec(cli).is_some_and(|s| s.can_spawn)
}

/// Whether the engine may be a roster subcli per config
/// (`canBeSubcli`, dynamic).
pub fn can_be_subcli(cli: &str) -> bool {
    subcli_spec(cli).is_some_and(|s| s.can_be_subcli)
}

/// Whether a subcli spec exists for the engine in `engines.json`.
pub fn has_adapter(cli: &str) -> bool {
    subcli_spec(cli).is_some()
}

/// Union of `envPassthrough` keys across every engine in
/// `engines.json` that carries a subcli spec (dynamic; legacy
/// `collectSubcliEnginePassthroughKeys`).
pub fn collect_all_env_passthrough_keys() -> BTreeSet<String> {
    collect_env_passthrough_keys_from(&load_default_engines_json())
}

/// [`collect_all_env_passthrough_keys`] over an explicit document.
pub fn collect_env_passthrough_keys_from(engines: &Option<Value>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let Some(engines) = engines else {
        return keys;
    };
    let Some(map) = engines.get("engines").and_then(Value::as_object) else {
        return keys;
    };
    for (_, engine) in map {
        if let Some(sc) = engine.get("subcli")
            && sc.is_object()
        {
            for key in json_str_vec(sc, "envPassthrough") {
                let trimmed = key.trim();
                if !trimmed.is_empty() {
                    keys.insert(trimmed.to_string());
                }
            }
        }
    }
    keys
}

const SUBCLI_BASE_WHITELIST: &[&str] = &[
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "PATH",
    "XDG_RUNTIME_DIR",
    "TMPDIR",
    "CODINGHUB_SUBCLI_JOB",
    "CODINGHUB_PROJECT_ROOT",
];

fn is_strip_key(key: &str) -> bool {
    key.starts_with("HC_")
        || key.starts_with("HERDR_")
        || key.starts_with("TMUX")
        || key.starts_with("CODINGHUB_PANE_")
        || key.starts_with("CLAUDE")
}

/// Options for [`build_subcli_env`].
#[derive(Debug, Clone, Default)]
pub struct BuildEnvOpts {
    /// `read` (default) or `write`.
    pub role: String,
    /// Base environment to whitelist from.
    pub base_env: BTreeMap<String, String>,
    /// Extra env entries applied last (before test-mode marking).
    pub extra_env: BTreeMap<String, String>,
    /// Explicit HOME override.
    pub home: Option<String>,
    /// Job id -> `CODINGHUB_SUBCLI_JOB`.
    pub job_id: Option<String>,
    /// Project root -> `CODINGHUB_PROJECT_ROOT`.
    pub project_root: Option<String>,
    /// Cargo target dir for write jobs.
    pub cargo_target_dir: Option<String>,
    /// Allocated worktree port -> `CODINGHUB_WORKTREE_PORT`.
    pub worktree_port: Option<u16>,
    /// Explicit parsed `engines.json` document (dynamic spec source;
    /// `None` loads the default document).
    pub engines_json: Option<Value>,
    /// Explicit `engines.json` path (dynamic spec source).
    pub engines_json_path: Option<PathBuf>,
}

/// Builds the isolated subcli child environment (legacy
/// `buildSubcliEnv`): whitelist + spec env/passthrough, `TERM`,
/// write jobs get `CODINGHUB_TEST=1` and `CARGO_TARGET_DIR`; strip
/// keys (`HC_*`, `HERDR_*`, `TMUX*`, `CODINGHUB_PANE_*`, `CLAUDE*`)
/// are always removed.
pub fn build_subcli_env(cli: &str, opts: &BuildEnvOpts) -> BTreeMap<String, String> {
    let engines = resolve_engines_value(opts.engines_json.as_ref(), opts.engines_json_path.as_deref())
        .unwrap_or_else(|_| load_default_engines_json().unwrap_or(Value::Null));
    let spec = subcli_spec_from_engines(&engines, cli);
    let role_write = opts.role == "write";
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let home = opts.home.clone().filter(|h| !h.trim().is_empty()).map(|h| h.trim().to_string())
        .unwrap_or_else(|| crate::backends::resolve_host_home(&opts.base_env));
    if !home.is_empty() { env.insert("HOME".to_string(), home.clone()); }
    for key in SUBCLI_BASE_WHITELIST {
        if let Some(v) = opts.base_env.get(*key) && !v.is_empty() {
            env.insert(key.to_string(), v.clone());
        }
    }
    if let Some(p) = path_norm::prepend_user_cargo_and_local_bin(env.get("PATH").map(String::as_str), &home) {
        env.insert("PATH".to_string(), p);
    }
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    if let Some(job) = &opts.job_id && !job.trim().is_empty() {
        env.insert("CODINGHUB_SUBCLI_JOB".to_string(), job.trim().to_string());
    }
    if let Some(root) = &opts.project_root && !root.trim().is_empty() {
        env.insert("CODINGHUB_PROJECT_ROOT".to_string(), root.trim().to_string());
    }
    if role_write {
        // Trimmed; whitespace-only/empty values are never written.
        let target = opts
            .cargo_target_dir
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .or_else(|| {
                opts.base_env
                    .get("CARGO_TARGET_DIR")
                    .map(|t| t.trim())
                    .filter(|t| !t.is_empty())
            });
        if let Some(target) = target {
            env.insert("CARGO_TARGET_DIR".to_string(), target.to_string());
        }
    }
    if let Some(port) = opts.worktree_port
        && port > 0
    {
        env.insert("CODINGHUB_WORKTREE_PORT".to_string(), port.to_string());
    }
    if let Some(spec) = &spec {
        for (k, v) in &spec.env {
            env.insert(k.clone(), v.clone());
        }
        for k in &spec.env_passthrough {
            if k.is_empty() || is_strip_key(k) {
                continue;
            }
            if let Some(v) = opts.base_env.get(k)
                && !v.is_empty()
            {
                env.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in &opts.extra_env {
        env.insert(k.clone(), v.clone());
    }
    if role_write {
        // 094 S2: write children explicitly enter test mode (test guard
        // refuses writes to the real registered project); read does not.
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
    }
    env.retain(|k, _| !is_strip_key(k));
    env
}

/// Strips YAML frontmatter (`---` fences) from a role prompt file
/// and trims the remainder (legacy `readRolePromptText` shape).
pub fn strip_role_prompt_frontmatter(raw: &str) -> String {
    let mut rest = raw;
    if let Some(after) = rest
        .strip_prefix("---\r\n")
        .or_else(|| rest.strip_prefix("---\n"))
    {
        rest = after;
        let mut search_from = 0usize;
        while let Some(rel) = rest[search_from..].find("\n---") {
            let fence_at = search_from + rel + 1;
            let after_fence = &rest[fence_at + 3..];
            if after_fence.is_empty()
                || after_fence.starts_with('\n')
                || after_fence.starts_with("\r\n")
            {
                rest = if let Some(stripped) = after_fence
                    .strip_prefix("\r\n")
                    .or_else(|| after_fence.strip_prefix('\n'))
                {
                    stripped
                } else {
                    after_fence
                };
                break;
            }
            search_from = fence_at + 3;
        }
    }
    rest.trim().to_string()
}

/// Reads one role prompt from candidate files (explicit file first
/// for the current role, then `<roles_dir>/<role>.md`), stripping
/// frontmatter. Missing/unreadable/empty-after-strip is an error —
/// there is deliberately NO fallback prompt text.
fn read_role_prompt_text(
    candidates: &[PathBuf],
    role_name: &str,
) -> SubcliResult<String> {
    for candidate in candidates {
        if let Ok(raw) = std::fs::read_to_string(candidate) {
            let stripped = strip_role_prompt_frontmatter(&raw);
            if !stripped.is_empty() {
                return Ok(stripped);
            }
        }
    }
    let shown = candidates
        .first()
        .map(|c| c.display().to_string())
        .unwrap_or_else(|| format!("roles/{role_name}.md"));
    Err(SubcliError::io(format!(
        "角色提示词文件不存在、不可读或剥离 frontmatter 后为空: {shown}（role={role_name}），拒绝使用兜底提示词"
    )))
}

/// Resolves the roles directory: an explicit directory wins, then
/// `<install_root>/scripts/subcli/roles`.
pub fn resolve_roles_dir(
    role_prompt_dir: Option<&Path>,
    install_root: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = role_prompt_dir.filter(|d| !d.as_os_str().is_empty()) {
        return Some(dir.to_path_buf());
    }
    install_root
        .filter(|r| !r.as_os_str().is_empty())
        .map(|r| r.join("scripts").join("subcli").join("roles"))
}

/// Reads both real role prompt files (`read.md`/`write.md`) with
/// frontmatter stripped; any failure is an error (no fallback).
pub fn resolve_role_prompts(
    current_role: &str,
    role_prompt_file: Option<&str>,
    role_prompt_dir: Option<&Path>,
    install_root: Option<&Path>,
) -> SubcliResult<(String, String)> {
    let dir = resolve_roles_dir(role_prompt_dir, install_root);
    let candidates = |name: &str| -> Vec<PathBuf> {
        let mut out = Vec::new();
        if name == current_role
            && let Some(file) = role_prompt_file.filter(|f| !f.trim().is_empty())
        {
            out.push(PathBuf::from(file.trim()));
        }
        if let Some(dir) = &dir {
            out.push(dir.join(format!("{name}.md")));
        }
        out
    };
    let read_prompt = read_role_prompt_text(&candidates("read"), "read")?;
    let write_prompt = read_role_prompt_text(&candidates("write"), "write")?;
    Ok((read_prompt, write_prompt))
}

fn build_opencode_config_content(
    role: &str,
    read_prompt: &str,
    write_prompt: &str,
    agent_name: &str,
    policy: Option<&ResolvedPolicy>,
) -> String {
    let mut read_perm: BTreeMap<String, Value> = BTreeMap::new();
    let mut write_perm: BTreeMap<String, Value> = BTreeMap::new();
    let deny = Value::String("deny".to_string());
    let allow = Value::String("allow".to_string());
    read_perm.insert("*".into(), deny.clone());
    for tool in ["read", "grep", "glob", "list"] {
        read_perm.insert(tool.into(), allow.clone());
    }
    for tool in [
        "bash",
        "shell",
        "edit",
        "write",
        "patch",
        "task",
        "subagent",
        "webfetch",
        "websearch",
        "browser",
        "question",
        "skill",
    ] {
        read_perm.insert(tool.into(), deny.clone());
    }
    write_perm.insert("*".into(), allow.clone());
    for tool in [
        "task",
        "subagent",
        "webfetch",
        "websearch",
        "browser",
        "question",
    ] {
        write_perm.insert(tool.into(), deny.clone());
    }
    if let Some(policy) = policy {
        let read_net = if policy.network && role == "read" {
            allow.clone()
        } else {
            deny.clone()
        };
        for tool in &policy.network_tools {
            read_perm.insert(tool.clone(), read_net.clone());
            write_perm.insert(tool.clone(), deny.clone());
        }
        for tool in &policy.denied_tools {
            read_perm.insert(tool.clone(), deny.clone());
            write_perm.insert(tool.clone(), deny.clone());
        }
        if policy.external_dir_mode == "permission_map" && !policy.allowed_read_abs_dirs.is_empty()
        {
            let forbidden: std::collections::BTreeSet<String> =
                policy.forbidden_dirs.iter().cloned().collect();
            let mut read_ext: BTreeMap<String, Value> = BTreeMap::new();
            read_ext.insert("*".into(), deny.clone());
            for dir in &policy.allowed_read_abs_dirs {
                let dir_s = dir.to_string_lossy().into_owned();
                if dir_s.is_empty() || dir_s == "/" {
                    continue;
                }
                let base = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if forbidden.contains(&base) {
                    continue;
                }
                read_ext.insert(dir_s.clone(), allow.clone());
                read_ext.insert(format!("{dir_s}/**"), allow.clone());
            }
            read_perm.insert(
                "external_directory".into(),
                Value::Object(
                    read_ext
                        .into_iter()
                        .collect::<serde_json::Map<String, Value>>(),
                ),
            );
            let wt = policy.worktree_abs_dir.to_string_lossy().into_owned();
            let wt_base = policy
                .worktree_abs_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let has_wt = !wt.is_empty() && wt != "/" && !forbidden.contains(&wt_base);
            let mut write_ext: BTreeMap<String, Value> = BTreeMap::new();
            if has_wt {
                write_ext.insert("*".into(), deny.clone());
                for dir in &policy.allowed_read_abs_dirs {
                    let dir_s = dir.to_string_lossy().into_owned();
                    if dir_s.is_empty() || dir_s == "/" {
                        continue;
                    }
                    let base = dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if forbidden.contains(&base) || base == "repo" || base == "ref" {
                        continue;
                    }
                    write_ext.insert(dir_s.clone(), allow.clone());
                    write_ext.insert(format!("{dir_s}/**"), allow.clone());
                }
                write_ext.insert(wt.clone(), allow.clone());
                write_ext.insert(format!("{wt}/**"), allow.clone());
            } else if let Some(existing) = read_perm.get("external_directory") {
                write_ext = existing
                    .as_object()
                    .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                    .unwrap_or_default();
            }
            write_perm.insert(
                "external_directory".into(),
                Value::Object(
                    write_ext
                        .into_iter()
                        .collect::<serde_json::Map<String, Value>>(),
                ),
            );
        }
    }
    let perm_value = |perm: &BTreeMap<String, Value>| -> Value {
        Value::Object(
            perm.clone()
                .into_iter()
                .collect::<serde_json::Map<String, Value>>(),
        )
    };
    let mut agents: BTreeMap<String, Value> = BTreeMap::new();
    agents.insert(
        "subcli-read".into(),
        serde_json::json!({
            "description": "CodingHub subcli read-only agent",
            "mode": "primary",
            "prompt": read_prompt,
            "permission": perm_value(&read_perm),
        }),
    );
    agents.insert(
        "subcli-write".into(),
        serde_json::json!({
            "description": "CodingHub subcli bounded write worker",
            "mode": "primary",
            "prompt": write_prompt,
            "permission": perm_value(&write_perm),
        }),
    );
    if !agent_name.is_empty() && agent_name != "subcli-read" && agent_name != "subcli-write" {
        let (prompt, perm) = if role == "write" {
            (write_prompt, &write_perm)
        } else {
            (read_prompt, &read_perm)
        };
        agents.insert(
            agent_name.to_string(),
            serde_json::json!({
                "description": format!("CodingHub subcli {role} agent"),
                "mode": "primary",
                "prompt": prompt,
                "permission": perm_value(perm),
            }),
        );
    }
    serde_json::json!({ "agent": agents }).to_string()
}

/// Options for [`build_subcli_argv`].
#[derive(Debug, Clone, Default)]
pub struct BuildArgvOpts {
    /// `read` or `write` (required-ish; defaults to read).
    pub role: String,
    /// `run` (default) or `resume`.
    pub mode: String,
    /// Session id for resume mode.
    pub session_id: Option<String>,
    /// Model id.
    pub model: Option<String>,
    /// Thinking effort.
    pub effort: Option<String>,
    /// Prompt text appended after `--` when non-empty.
    pub prompt: String,
    /// Session directory (specs with a session-dir flag).
    pub session_dir: Option<String>,
    /// Role system-prompt file (absolute path) passed via the
    /// spec's role-prompt flag (pi/omp) and read for the opencode
    /// config content when it matches the current role.
    pub role_prompt_file: Option<String>,
    /// Explicit roles directory holding `read.md`/`write.md`.
    pub role_prompt_dir: Option<PathBuf>,
    /// Install root; roles live under
    /// `<install_root>/scripts/subcli/roles`.
    pub install_root: Option<PathBuf>,
    /// Explicit parsed `engines.json` document (dynamic specs).
    pub engines_json: Option<Value>,
    /// Explicit `engines.json` path (dynamic specs).
    pub engines_json_path: Option<PathBuf>,
    /// Custom agent override.
    pub agent: Option<String>,
    /// Pre-resolved policy (preferred path).
    pub policy: Option<ResolvedPolicy>,
    /// Policy reject to surface (mirrors JS `policy.ok === false`).
    pub policy_reject_code: Option<String>,
    /// Policy reject message.
    pub policy_reject_error: Option<String>,
    /// Base environment for env building.
    pub base_env: BTreeMap<String, String>,
    /// Explicit HOME.
    pub home: Option<String>,
    /// Job id.
    pub job_id: Option<String>,
    /// Project root.
    pub project_root: Option<String>,
    /// Cargo target dir.
    pub cargo_target_dir: Option<String>,
    /// Worktree port.
    pub worktree_port: Option<u16>,
    /// Extra env.
    pub extra_env: BTreeMap<String, String>,
    /// pi network extension override path.
    pub pi_web_extension_path: Option<String>,
}

/// Built argv triple.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltArgv {
    /// Binary to execute.
    pub bin: String,
    /// Argument vector (excluding binary).
    pub argv: Vec<String>,
    /// Child environment.
    pub env: BTreeMap<String, String>,
}

/// Builds headless argv + env for an engine (legacy
/// `buildSubcliArgv`), including policy-driven tool merging:
/// omp read+network merges network tools; pi read+network with a
/// discovered extension merges retrieval tools (never bash/edit/
/// write/patch). Engines whose dynamic spec does not allow
/// `canBeSubcli` are rejected before anything is built.
pub fn build_subcli_argv(cli: &str, opts: &BuildArgvOpts) -> SubcliResult<BuiltArgv> {
    let engines = resolve_engines_value(
        opts.engines_json.as_ref(),
        opts.engines_json_path.as_deref(),
    )?;
    let spec = subcli_spec_from_engines(&engines, cli).filter(|s| s.can_be_subcli);
    let Some(spec) = spec else {
        return Err(SubcliError::invalid_params(format!(
            "Engine '{cli}' cannot run as subcli"
        )));
    };
    let role = if opts.role.is_empty() {
        "read"
    } else {
        &opts.role
    };
    if role != "read" && role != "write" {
        return Err(SubcliError::invalid_params(format!(
            "Invalid subcli role '{role}': expected 'read' or 'write'"
        )));
    }
    let mode = if opts.mode.is_empty() {
        "run"
    } else {
        &opts.mode
    };
    if mode != "run" && mode != "resume" {
        return Err(SubcliError::invalid_params(format!(
            "Invalid subcli mode '{mode}': expected 'run' or 'resume'"
        )));
    }
    let session_id = opts
        .session_id
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    if mode == "resume" && session_id.is_empty() {
        return Err(SubcliError::invalid_params(format!(
            "sessionId is required for subcli resume ({cli})"
        )));
    }
    let model = opts.model.clone().unwrap_or_default().trim().to_string();
    let effort = opts.effort.clone().unwrap_or_default().trim().to_string();
    if !effort.is_empty() && !spec.efforts.is_empty() && !spec.efforts.iter().any(|e| e == &effort)
    {
        return Err(SubcliError::invalid_params(format!(
            "Invalid effort '{effort}' for engine '{cli}'; allowed: {}",
            spec.efforts.join(", ")
        )));
    }
    if opts.policy_reject_code.is_some() {
        return Err(SubcliError::for_code(
            crate::error::codes::POLICY_INVALID,
            opts.policy_reject_error
                .clone()
                .unwrap_or_else(|| "codinghub subcli 策略拒绝派发".to_string()),
        )
        .with_reason(opts.policy_reject_code.clone().unwrap()));
    }
    let effective_policy: Option<&ResolvedPolicy> = opts.policy.as_ref();
    let template = if mode == "resume" {
        &spec.resume_template
    } else {
        &spec.run_template
    };
    let mut argv: Vec<String> = template
        .iter()
        .map(|tok| {
            if tok == "{sessionId}" {
                session_id.clone()
            } else {
                tok.clone()
            }
        })
        .collect();
    let mut env = build_subcli_env(
        cli,
        &BuildEnvOpts {
            role: role.to_string(),
            base_env: opts.base_env.clone(),
            extra_env: opts.extra_env.clone(),
            home: opts.home.clone(),
            job_id: opts.job_id.clone(),
            project_root: opts.project_root.clone(),
            cargo_target_dir: opts.cargo_target_dir.clone(),
            worktree_port: opts.worktree_port,
            engines_json: opts.engines_json.clone(),
            engines_json_path: opts.engines_json_path.clone(),
        },
    );
    // pi read-only network extension discovery.
    let mut pi_ext_path: Option<String> = None;
    if spec.adapter == "pi"
        && role == "read"
        && effective_policy.is_some_and(|p| p.network)
        && effective_policy.is_some_and(|p| !p.network_tools.is_empty())
    {
        let policy = effective_policy.expect("checked");
        let home = env.get("HOME").cloned();
        let agent_dir = env.get("PI_CODING_AGENT_DIR").cloned();
        let override_path = opts
            .pi_web_extension_path
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| opts.base_env.get("CODINGHUB_PI_WEB_EXTENSION").cloned());
        let entries: Vec<String> = if policy.network_extension_entries.is_empty() {
            vec!["dist/index.js".to_string(), "index.ts".to_string()]
        } else {
            policy.network_extension_entries.clone()
        };
        let pkg = if policy.network_extension_package.is_empty() {
            "pi-web-access"
        } else {
            &policy.network_extension_package
        };
        pi_ext_path = crate::policy::resolve_pi_network_extension(
            home.as_deref().map(std::path::Path::new),
            agent_dir.as_deref().map(std::path::Path::new),
            pkg,
            &entries,
            override_path.as_deref().map(std::path::Path::new),
        )
        .map(|p| p.to_string_lossy().into_owned());
        if let Some(ext) = &pi_ext_path {
            argv.push("-e".to_string());
            argv.push(ext.clone());
            if policy.network_retrieval_only {
                env.insert("PI_WEB_ACCESS_RETRIEVAL_ONLY".to_string(), "1".to_string());
            }
        }
    }
    // pi model-provider extension discovery (role/network-independent).
    if spec.adapter == "pi" && let Some(pol) = effective_policy && let Some((prov, _)) = model.split_once('/') && let Some(pkg) = pol.model_extension_packages.get(prov) {
        let fb = ["dist/index.js".to_string(), "index.ts".to_string()];
        let ent = if pol.model_extension_entries.is_empty() { &fb[..] } else { &pol.model_extension_entries };
        if let Some(ext) = crate::policy::resolve_pi_network_extension(env.get("HOME").map(std::path::Path::new), env.get("PI_CODING_AGENT_DIR").map(std::path::Path::new), pkg, ent, None) {
            argv.extend(["-e".to_string(), ext.to_string_lossy().into_owned()]);
        }
    }
    // Tools flag with policy network merges.
    if let (Some(flag), Some(tools_value)) = (&spec.tools_flag, spec.tools.get(role)) {
        let mut tools_value = tools_value.clone();
        let net_read = effective_policy.is_some_and(|p| p.network) && role == "read";
        if spec.adapter == "omp"
            && net_read
            && let Some(policy) = effective_policy
        {
            tools_value = merge_tool_csv(&tools_value, &policy.network_tools, false);
        }
        if spec.adapter == "pi"
            && net_read
            && pi_ext_path.is_some()
            && let Some(policy) = effective_policy
        {
            tools_value = merge_tool_csv(&tools_value, &policy.network_tools, true);
        }
        argv.push(flag.clone());
        argv.push(tools_value);
    }
    let custom_agent = opts.agent.clone().unwrap_or_default().trim().to_string();
    let target_agent = if !custom_agent.is_empty() {
        custom_agent.clone()
    } else {
        spec.agents.get(role).cloned().unwrap_or_default()
    };
    if let Some(flag) = &spec.agent_flag
        && !target_agent.is_empty()
    {
        argv.push(flag.clone());
        argv.push(target_agent.clone());
    }
    if let (Some(dir), Some(flag)) = (&opts.session_dir, &spec.session_dir_flag)
        && !dir.trim().is_empty()
    {
        argv.push(flag.clone());
        argv.push(dir.clone());
    }
    if spec.effort_format == "hashVariant" {
        if !model.is_empty() {
            let flag = spec
                .model_flag
                .clone()
                .unwrap_or_else(|| "--model".to_string());
            let mval = if !effort.is_empty() && !model.contains('#') {
                format!("{model}#{effort}")
            } else {
                model.clone()
            };
            argv.push(flag);
            argv.push(mval);
        }
    } else {
        if !model.is_empty() {
            let flag = spec
                .model_flag
                .clone()
                .unwrap_or_else(|| "--model".to_string());
            argv.push(flag);
            argv.push(model.clone());
        }
        if !effort.is_empty() {
            let flag = spec
                .effort_flag
                .clone()
                .unwrap_or_else(|| "--thinking".to_string());
            argv.push(flag);
            argv.push(effort.clone());
        }
    }
    if let (Some(rpf), Some(flag)) = (&opts.role_prompt_file, &spec.role_prompt_flag)
        && !rpf.trim().is_empty()
    {
        argv.push(flag.clone());
        argv.push(rpf.clone());
    }
    if spec.adapter == "opencode" {
        let (read_prompt, write_prompt) = resolve_role_prompts(
            role,
            opts.role_prompt_file.as_deref(),
            opts.role_prompt_dir.as_deref(),
            opts.install_root.as_deref(),
        )?;
        env.insert(
            "OPENCODE_CONFIG_CONTENT".to_string(),
            build_opencode_config_content(
                role,
                &read_prompt,
                &write_prompt,
                &target_agent,
                effective_policy,
            ),
        );
    }
    if !opts.prompt.is_empty() {
        argv.push("--".to_string());
        argv.push(opts.prompt.clone());
    }
    Ok(BuiltArgv {
        bin: spec.binary.clone(),
        argv,
        env,
    })
}

fn merge_tool_csv(base: &str, extra: &[String], drop_write_tools: bool) -> String {
    let mut merged: Vec<String> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for tool in base.split(',').chain(extra.iter().map(String::as_str)) {
        let trimmed = tool.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        if drop_write_tools && ["bash", "edit", "write", "patch"].contains(&trimmed) {
            continue;
        }
        merged.push(trimmed.to_string());
    }
    merged.join(",")
}

// ============================================================================
// Event parsing
// ============================================================================

/// Accumulated usage counters.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedUsage {
    /// Input tokens.
    pub input: i64,
    /// Output tokens.
    pub output: i64,
    /// Cache-read tokens.
    pub cache_read: i64,
    /// Cache-write tokens.
    pub cache_write: i64,
    /// Reasoning tokens.
    pub reasoning: i64,
    /// Total tokens.
    pub total_tokens: i64,
    /// Cost (currency units as reported).
    pub cost: f64,
}

impl ParsedUsage {
    /// Converts to the RPC `SubcliUsage` DTO.
    pub fn to_rpc_usage(&self) -> SubcliUsage {
        SubcliUsage {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            reasoning: self.reasoning,
            total_tokens: self.total_tokens,
            cost: if self.cost.fract() == 0.0 {
                ScalarValue::Int(self.cost as i64)
            } else {
                ScalarValue::Float(self.cost)
            },
            extra: Default::default(),
        }
    }
}

/// One tool call observed in the event stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRecord {
    /// Tool call id.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Status (`running`/`completed`/`error`/engine-specific).
    pub status: String,
    /// Whether the call errored.
    pub is_error: bool,
}

/// Parsed headless event stream state.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedEvents {
    /// Native session id.
    pub session_id: Option<String>,
    /// Final assistant text.
    pub final_text: String,
    /// Stop reason (`stop`/`toolUse`/`length`/`aborted`/`error`…).
    pub stop_reason: Option<String>,
    /// Last error message.
    pub error_message: Option<String>,
    /// Usage counters.
    pub usage: ParsedUsage,
    /// Auto-retry exhausted (pi/omp).
    pub auto_retry_exhausted: bool,
    /// Whether the stream settled (terminal).
    pub settled: bool,
    /// Whether the run was aborted.
    pub aborted: bool,
    /// Tool calls in first-seen order.
    pub tool_calls: Vec<ToolCallRecord>,
    /// Number of parsed JSON events.
    pub event_count: i64,
    /// Last event timestamp (epoch ms).
    pub last_event_at: Option<i64>,
}

fn num_field(value: &Value) -> i64 {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Value::String(s) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn get_num(obj: &Value, key: &str) -> i64 {
    obj.get(key).map(num_field).unwrap_or(0)
}

fn get_f64(obj: &Value, key: &str) -> f64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn get_str<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn to_epoch_ms(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) if !s.trim().is_empty() => crate::jobs::parse_timestamp_ms(s),
        _ => None,
    }
}

fn upsert_tool_call(
    calls: &mut Vec<ToolCallRecord>,
    id: Option<&str>,
    name: Option<&str>,
    status: Option<&str>,
    is_error: Option<bool>,
) {
    let id = id
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("tool_{}", calls.len() + 1));
    if let Some(existing) = calls.iter_mut().find(|c| c.id == id) {
        if let Some(name) = name.filter(|s| !s.is_empty()) {
            existing.name = name.to_string();
        }
        if let Some(status) = status.filter(|s| !s.is_empty()) {
            existing.status = status.to_string();
        }
        if let Some(err) = is_error {
            existing.is_error = err;
        }
        return;
    }
    calls.push(ToolCallRecord {
        id,
        name: name
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string(),
        status: status
            .filter(|s| !s.is_empty())
            .unwrap_or("running")
            .to_string(),
        is_error: is_error.unwrap_or(false),
    });
}

fn accumulate_pi_usage(usage: &mut ParsedUsage, raw: &Value) {
    if !raw.is_object() {
        return;
    }
    usage.input += get_num(raw, "input");
    usage.output += get_num(raw, "output");
    usage.cache_read += get_num(raw, "cacheRead");
    usage.cache_write += get_num(raw, "cacheWrite");
    usage.reasoning += get_num(raw, "reasoning")
        + if raw.get("reasoning").is_none() {
            get_num(raw, "reasoningTokens")
        } else {
            0
        };
    usage.total_tokens += get_num(raw, "totalTokens");
    match raw.get("cost") {
        Some(Value::Number(n)) => {
            if let Some(f) = n.as_f64()
                && f.is_finite()
            {
                usage.cost += f;
            }
        }
        Some(cost_obj) if cost_obj.is_object() => {
            usage.cost += get_f64(cost_obj, "total");
        }
        _ => {}
    }
}

fn extract_text_blocks(content: &Value) -> String {
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    let mut parts = String::new();
    for item in arr {
        if item.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = item.get("text").and_then(Value::as_str)
        {
            parts.push_str(text);
        }
    }
    parts
}

fn parse_pi_or_omp_event(ev: &Value, state: &mut ParsedEvents, adapter: &str) {
    let ts = to_epoch_ms(ev.get("timestamp")).or_else(|| {
        ev.get("message")
            .and_then(|m| to_epoch_ms(m.get("timestamp")))
    });
    if ts.is_some() {
        state.last_event_at = ts;
    }
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    match ev_type {
        "session" => {
            if let Some(id) = get_str(ev, "id") {
                state.session_id = Some(id.to_string());
            }
        }
        "tool_execution_start" => {
            upsert_tool_call(
                &mut state.tool_calls,
                get_str(ev, "toolCallId"),
                get_str(ev, "toolName"),
                Some("running"),
                Some(false),
            );
        }
        "tool_execution_end" => {
            let is_error = ev.get("isError").and_then(Value::as_bool).unwrap_or(false);
            upsert_tool_call(
                &mut state.tool_calls,
                get_str(ev, "toolCallId"),
                get_str(ev, "toolName"),
                Some(if is_error { "error" } else { "completed" }),
                Some(is_error),
            );
        }
        "message_end" => {
            let Some(msg) = ev.get("message") else { return };
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "toolResult" {
                let is_error = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                upsert_tool_call(
                    &mut state.tool_calls,
                    get_str(msg, "toolCallId"),
                    None,
                    Some(if is_error { "error" } else { "completed" }),
                    Some(is_error),
                );
                return;
            }
            if role == "assistant" {
                if let Some(usage) = msg.get("usage") {
                    accumulate_pi_usage(&mut state.usage, usage);
                }
                if let Some(content) = msg.get("content").and_then(Value::as_array) {
                    for item in content {
                        if item.get("type").and_then(Value::as_str) == Some("toolCall") {
                            upsert_tool_call(
                                &mut state.tool_calls,
                                get_str(item, "id"),
                                get_str(item, "name"),
                                Some("running"),
                                None,
                            );
                        }
                    }
                }
                let txt = msg
                    .get("content")
                    .map(extract_text_blocks)
                    .unwrap_or_default();
                if !txt.is_empty() {
                    state.final_text = txt;
                }
                if let Some(stop) = get_str(msg, "stopReason") {
                    state.stop_reason = Some(stop.to_string());
                    if stop == "aborted" {
                        state.aborted = true;
                    }
                }
                if let Some(err_msg) = get_str(msg, "errorMessage") {
                    let prefix = match msg.get("errorStatus") {
                        Some(Value::Number(n)) if !err_msg.contains(&n.to_string()) => {
                            format!("{n} ")
                        }
                        Some(Value::String(s)) if !err_msg.contains(s.as_str()) => {
                            format!("{s} ")
                        }
                        _ => String::new(),
                    };
                    state.error_message = Some(format!("{prefix}{err_msg}"));
                }
            }
        }
        "auto_retry_start" => {
            state.auto_retry_exhausted = false;
        }
        "auto_retry_end" => match ev.get("success").and_then(Value::as_bool) {
            Some(false) => {
                state.auto_retry_exhausted = true;
                if let Some(fe) = get_str(ev, "finalError") {
                    state.error_message = Some(fe.to_string());
                }
                if state.stop_reason.is_none() {
                    state.stop_reason = Some("error".to_string());
                }
            }
            Some(true) => state.auto_retry_exhausted = false,
            None => {}
        },
        "agent_end" => {
            if adapter == "omp" && ev.get("isTerminal").and_then(Value::as_bool) != Some(false) {
                state.settled = true;
            }
            if ev.get("aborted").and_then(Value::as_bool) == Some(true) {
                state.aborted = true;
                state.stop_reason = Some("aborted".to_string());
            }
        }
        "agent_settled" => {
            state.settled = true;
            if ev.get("aborted").and_then(Value::as_bool) == Some(true) {
                state.aborted = true;
                state.stop_reason = Some("aborted".to_string());
            }
        }
        _ => {}
    }
}

struct OpencodeTextCtx {
    last_message_id: String,
    buffer: String,
}

fn parse_opencode_event(ev: &Value, state: &mut ParsedEvents, text_ctx: &mut OpencodeTextCtx) {
    if let Some(ts) = to_epoch_ms(ev.get("timestamp")) {
        state.last_event_at = Some(ts);
    }
    if let Some(sid) = get_str(ev, "sessionID") {
        state.session_id = Some(sid.to_string());
    }
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let part = ev.get("part");
    match ev_type {
        "tool_use" => {
            if let Some(part) = part {
                let status = part
                    .get("state")
                    .and_then(|s| s.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                upsert_tool_call(
                    &mut state.tool_calls,
                    get_str(part, "id").or_else(|| get_str(part, "partID")),
                    get_str(part, "tool"),
                    Some(status),
                    Some(status == "error"),
                );
            }
        }
        "text" => {
            if let Some(part) = part {
                let msg_id = get_str(part, "messageID").unwrap_or("");
                let txt = part.get("text").and_then(Value::as_str).unwrap_or("");
                if !msg_id.is_empty() && msg_id == text_ctx.last_message_id {
                    text_ctx.buffer.push_str(txt);
                } else {
                    text_ctx.last_message_id = msg_id.to_string();
                    text_ctx.buffer = txt.to_string();
                }
                state.final_text = text_ctx.buffer.clone();
            }
        }
        "step_finish" => {
            if let Some(part) = part {
                let tokens = part.get("tokens").cloned().unwrap_or(Value::Null);
                let input = get_num(&tokens, "input");
                let output = get_num(&tokens, "output");
                let cache = tokens.get("cache").cloned().unwrap_or(Value::Null);
                let cache_read = get_num(&cache, "read");
                let cache_write = get_num(&cache, "write");
                let reasoning = get_num(&tokens, "reasoning");
                state.usage.input += input;
                state.usage.output += output;
                state.usage.cache_read += cache_read;
                state.usage.cache_write += cache_write;
                state.usage.reasoning += reasoning;
                state.usage.total_tokens += input + output + cache_read + cache_write + reasoning;
                state.usage.cost += get_f64(part, "cost");
                match part.get("reason").and_then(Value::as_str) {
                    Some("tool-calls") => {
                        state.stop_reason = Some("toolUse".to_string());
                        state.settled = false;
                    }
                    Some("stop") => {
                        state.stop_reason = Some("stop".to_string());
                        state.settled = true;
                    }
                    Some("length") | Some("max_tokens") => {
                        state.stop_reason = Some("length".to_string());
                        state.settled = true;
                    }
                    Some("aborted") | Some("cancelled") => {
                        state.stop_reason = Some("aborted".to_string());
                        state.aborted = true;
                        state.settled = true;
                    }
                    Some("error") => {
                        state.stop_reason = Some("error".to_string());
                        state.settled = true;
                    }
                    _ => {}
                }
            }
        }
        "error" => {
            state.stop_reason = Some("error".to_string());
            state.settled = true;
            match ev.get("error") {
                Some(Value::Object(_)) => {
                    let err = ev.get("error").expect("object");
                    let msg = [get_str(err, "type"), get_str(err, "message")]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(": ");
                    if !msg.is_empty() {
                        state.error_message = Some(msg);
                    }
                }
                Some(Value::String(s)) if !s.is_empty() => {
                    state.error_message = Some(s.clone());
                }
                _ => {
                    if let Some(m) = get_str(ev, "message") {
                        state.error_message = Some(m.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

/// Parses a headless event stream (text or pre-split lines) for an
/// engine. Unknown engines are an `INVALID_PARAMS` error; malformed
/// JSON lines are skipped (legacy tolerance).
pub fn parse_events(cli: &str, lines_or_text: &[String]) -> SubcliResult<ParsedEvents> {
    let Some(spec) = subcli_spec(cli).filter(|s| s.can_be_subcli) else {
        return Err(SubcliError::invalid_params(format!(
            "Unsupported subcli adapter: {cli}"
        )));
    };
    let adapter = spec.adapter.as_str();
    if adapter != "opencode" && adapter != "pi" && adapter != "omp" {
        return Err(SubcliError::invalid_params(format!(
            "Unsupported subcli adapter: {cli}"
        )));
    }
    let mut state = ParsedEvents::default();
    let mut text_ctx = OpencodeTextCtx {
        last_message_id: String::new(),
        buffer: String::new(),
    };
    for item in lines_or_text {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if !ev.is_object() {
            continue;
        }
        state.event_count += 1;
        match adapter {
            "opencode" => parse_opencode_event(&ev, &mut state, &mut text_ctx),
            _ => parse_pi_or_omp_event(&ev, &mut state, adapter),
        }
    }
    Ok(state)
}

/// Convenience: parse events from a single text blob.
pub fn parse_events_text(cli: &str, text: &str) -> SubcliResult<ParsedEvents> {
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    parse_events(cli, &lines)
}

/// Error classification buckets (legacy `classifyError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// Rate limited (retryable by waiting).
    RateLimit,
    /// Quota/billing exhausted.
    Quota,
    /// Configuration/auth error.
    Config,
    /// Transient/unknown.
    Transient,
}

fn pattern_matches(patterns: &[String], msg: &str) -> bool {
    for pat in patterns {
        if let Ok(re) = regex::RegexBuilder::new(pat).case_insensitive(true).build()
            && re.is_match(msg)
        {
            return true;
        }
    }
    false
}

const GENERIC_QUOTA_RE: &str = "(?i)quota|insufficient_quota|billing|credit balance|exhausted";
const GENERIC_RATE_LIMIT_RE: &str = "(?i)\\b429\\b|rate[_ -]?limit|too many requests";
const GENERIC_CONFIG_RE: &str = "(?i)\\b(?:400|401|403|404)\\b|model.*not found|model unavailable|provider\\.no-route|invalid[_ -]?api[_ -]?key|invalid credential|authentication_error|unauthorized|forbidden|permission_error|no api key";

/// Rate-limit judgement: hard quota signals win over rate-limit ones.
pub fn is_rate_limit_message(cli: &str, error_message: &str) -> bool {
    let msg = error_message.trim();
    if msg.is_empty() {
        return false;
    }
    if regex::Regex::new(GENERIC_QUOTA_RE).is_ok_and(|re| re.is_match(msg)) {
        return false;
    }
    if let Some(spec) = subcli_spec(cli)
        && pattern_matches(&spec.error_patterns.rate_limit, msg)
    {
        return true;
    }
    regex::Regex::new(GENERIC_RATE_LIMIT_RE).is_ok_and(|re| re.is_match(msg))
}

/// Classifies an error message for an engine.
pub fn classify_error(cli: &str, error_message: &str) -> ErrorClass {
    let msg = error_message.trim();
    if msg.is_empty() {
        return ErrorClass::Transient;
    }
    let spec = subcli_spec(cli);
    if is_rate_limit_message(cli, msg) {
        return ErrorClass::RateLimit;
    }
    if let Some(spec) = &spec {
        if pattern_matches(&spec.error_patterns.quota, msg) {
            return ErrorClass::Quota;
        }
        if pattern_matches(&spec.error_patterns.config, msg) {
            return ErrorClass::Config;
        }
    }
    if regex::Regex::new(GENERIC_QUOTA_RE).is_ok_and(|re| re.is_match(msg)) {
        return ErrorClass::Quota;
    }
    if regex::Regex::new(GENERIC_CONFIG_RE).is_ok_and(|re| re.is_match(msg)) {
        return ErrorClass::Config;
    }
    ErrorClass::Transient
}

/// Detects a leading `NEEDS_CONTEXT:` marker, returning the remainder.
pub fn detect_needs_context(final_text: &str) -> Option<String> {
    let trimmed = final_text.trim_start();
    trimmed
        .strip_prefix("NEEDS_CONTEXT:")
        .map(|rest| rest.trim().to_string())
}
