//! Roster (`ledger/roster.md`, the project's single configuration file)
//! parsing / rendering support / atomic write-back / v3.5 upgrade.
//!
//! Port of `scripts/roster.mjs` (1414 lines) core: constants,
//! `normalizeSeatRuntime` / `isLocalSeat` / `deriveVerifierMode`,
//! `defaultSubcliConfig`, `expandTilde` / `formatSeatEnvPath`,
//! `findProjectRoot`, `parseRosterContent` (+ legacy row branches),
//! `parseRoster`, `isMemberPaused`, contract-closed helpers,
//! `isValidSubcliName` / `validateSubcliRows`, `updateRosterMember`,
//! `renderSeatEnvSection` / `upsertRosterSeatEnv`, `upgradeRosterText` and
//! its file form. The CLI tail of the JS file is represented by
//! [`upgrade_roster`].
//!
//! Also ports `selectSubcliRowForSpawn` from `scripts/subcli.mjs` (I-194:
//! only the selected row is validated, other bad rows become warnings)
//! because the task places it in this module.
//!
//! Engine capability lookup in JS goes through `scripts/engines.mjs`
//! (`getEngineSpec` over `scripts/engines.json`). Rust resolves the live
//! `scripts/engines.json` catalog at runtime (env override → explicit
//! root → manifest/exe ancestors → XDG/home, mirroring
//! `codinghub-engines`; see [`resolve_engines_json_path`]) and parses its
//! `[engine.subcli]` blocks ([`load_live_engine_specs`]); the baked-in
//! baseline snapshot ([`baseline_engine_specs`]) is only the fallback
//! when no catalog file is found. A found-but-corrupt catalog is a hard
//! error for the fallible loaders ([`try_default_engine_specs`],
//! [`load_engine_specs_from_catalog`], [`load_engine_specs_from_root`]);
//! the infallible snapshot helpers ([`default_engine_specs`],
//! [`has_engine`]) fall back to the baseline in that case. Callers may
//! still override per-engine through [`ValidateSubcliOptions::engines`]
//! (or pass an explicit root/catalog to the loaders for deterministic
//! tests). `mode` defaults follow the
//! JS entry points exactly: `parseRosterContent` defaults to `S`,
//! `parseRosterText` (render.mjs) to absent/`None`, and the
//! renderer/`detectProjectMode` fall back to `M` — see
//! [`Roster::mode_or`].
//!
//! Relocated (Stage 185 C1427) from `codinghub-scaffold` into
//! `codinghub-project`; `codinghub-scaffold` re-exports this module so its
//! call sites and public names are unchanged. Path utilities
//! (`homedir` / `lexical_resolve`) live in [`crate::path_util`]. The
//! test-guard entry points are provided by [`crate::test_guard`]: this
//! module keeps the scaffold-era zero-arg `is_test_mode()` and
//! `(root, op, test_mode, test_real_registry) -> Result<(), String>`
//! `assert_writable_root` signatures as thin compatibility shells that
//! delegate to the explicit-env `test_guard` cores (JS `test-guard.mjs`
//! is authoritative for registry-path resolution — see those functions).

pub use crate::roster_cutover::{RosterCutoverParams, RosterCutoverResult, commit_roster_cutover, commit_roster_cutover_with_env};
use crate::path_util::{homedir_with_env, lexical_resolve};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// JS `SUBCLI_NAME_RE = /^[a-z][a-z0-9_-]{0,31}$/` (pattern text).
pub const SUBCLI_NAME_PATTERN: &str = "^[a-z][a-z0-9_-]{0,31}$";
/// JS `SUBCLI_RESERVED_NAMES`.
pub const SUBCLI_RESERVED_NAMES: &[&str] = &[
    "human",
    "watchdog",
    "rotate",
    "courier",
    "system",
    "unknown",
    "subcli",
];
/// JS `VALID_VERIFIER_MODES`.
pub const VALID_VERIFIER_MODES: &[&str] = &["standalone", "leader", "architect"];
/// JS `SUBCLI_TABLE_HEADER`.
pub const SUBCLI_TABLE_HEADER: &str =
    "| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |";
/// JS `SUBCLI_TABLE_SEP`.
pub const SUBCLI_TABLE_SEP: &str = "|---|---|---|---|---|---|---|---|";
/// JS `SEAT_ENV_HEADING`.
pub const SEAT_ENV_HEADING: &str = "## 席位环境";
/// JS `SEAT_ENV_TABLE_HEADER`.
pub const SEAT_ENV_TABLE_HEADER: &str = "| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |";
/// JS `SEAT_ENV_TABLE_SEP`.
pub const SEAT_ENV_TABLE_SEP: &str = "|---|---|---|---|---|";

// ---------------------------------------------------------------------------
// Data types (serde shapes mirror the JS objects)

/// One `## 成员` row. `engine`/`hc_term`/`native_id`/`home`/`space`/`status`
/// are `Option` to preserve JS `null` (human row) vs empty string.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RosterMember {
    /// JS `role` (always equals `name` for parsed rows).
    pub role: String,
    /// 名字 column.
    pub name: String,
    /// 职位 column.
    pub position: String,
    /// 引擎 column (`null` for human).
    pub engine: Option<String>,
    /// hc终端 column.
    pub hc_term: Option<String>,
    /// 原生会话id column.
    pub native_id: Option<String>,
    /// 主目录 column.
    pub home: Option<String>,
    /// space column.
    pub space: Option<String>,
    /// 运行归属 column; JS human rows omit it, Rust uses `"local"`.
    pub runtime: String,
    /// 状态 column (`null` for human).
    pub status: Option<String>,
    /// 备注 column.
    pub note: String,
}

impl RosterMember {
    /// Convenience constructor for a fully-specified non-human member.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: &str,
        position: &str,
        engine: &str,
        hc_term: &str,
        native_id: &str,
        home: &str,
        space: &str,
        runtime: &str,
        status: &str,
        note: &str,
    ) -> Self {
        Self {
            role: name.to_string(),
            name: name.to_string(),
            position: position.to_string(),
            engine: Some(engine.to_string()),
            hc_term: Some(hc_term.to_string()),
            native_id: Some(native_id.to_string()),
            home: Some(home.to_string()),
            space: Some(space.to_string()),
            runtime: runtime.to_string(),
            status: Some(status.to_string()),
            note: note.to_string(),
        }
    }
}

/// One `### <seat>` block under `## 角色定义`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleDef {
    /// Seat name (JS `role`).
    pub role: String,
    /// `- model:` value.
    pub model: String,
    /// `- write:` split on `·`.
    pub write: Vec<String>,
}

/// One `worktree_seed` entry (`link <path>` / `copy <path>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeSeed {
    /// `link` or `copy`.
    pub mode: String,
    /// Seed path (relative to `repo/`).
    pub path: String,
}

fn default_rate_limit() -> Option<u32> {
    Some(180)
}
fn default_max_running() -> u32 {
    4
}
fn default_timeout_minutes() -> u32 {
    60
}
fn default_stall_minutes() -> u32 {
    10
}
fn default_max_attempts() -> u32 {
    3
}
fn default_max_write() -> u32 {
    3
}
fn default_gc_days() -> u32 {
    3
}

/// `## subcli` parameter block. Optional keys (`rateLimitWaitSeconds`,
/// `worktreeSetup`, `worktreeTeardown`, `backend`) are `None` when the JS
/// object omits the key (parse deletes `rateLimitWaitSeconds` when the
/// line is absent).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubcliConfig {
    #[serde(default = "default_max_running")]
    pub max_running: u32,
    #[serde(default = "default_timeout_minutes")]
    pub timeout_minutes: u32,
    #[serde(default = "default_stall_minutes")]
    pub stall_minutes: u32,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(
        default = "default_rate_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub rate_limit_wait_seconds: Option<u32>,
    #[serde(default = "default_max_write")]
    pub max_write: u32,
    #[serde(default = "default_gc_days")]
    pub gc_days: u32,
    #[serde(default)]
    pub worktree_seed: Vec<WorktreeSeed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_setup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_teardown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl Default for SubcliConfig {
    fn default() -> Self {
        Self {
            max_running: 4,
            timeout_minutes: 60,
            stall_minutes: 10,
            max_attempts: 3,
            rate_limit_wait_seconds: Some(180),
            max_write: 3,
            gc_days: 3,
            worktree_seed: Vec::new(),
            worktree_setup: None,
            worktree_teardown: None,
            backend: None,
        }
    }
}

/// JS `defaultSubcliConfig()`.
pub fn default_subcli_config() -> SubcliConfig {
    SubcliConfig::default()
}

/// One `## subcli` table row.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliRow {
    /// 名字.
    pub name: String,
    /// 父级名字.
    pub parent_name: String,
    /// 父级终端.
    pub parent_term: String,
    /// CLI.
    pub cli: String,
    /// 模型.
    pub model: String,
    /// 思考 (`—` normalises to empty on parse).
    pub effort: String,
    /// 状态.
    pub status: String,
    /// 备注.
    pub note: String,
}

/// One `## 席位环境` row; paths are stored expanded (absolute).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEnv {
    /// 名字.
    pub name: String,
    /// 引擎 (`—` when the cell is empty on parse).
    pub engine: String,
    /// 原生会话id (`—` when empty on parse).
    pub native_id: String,
    /// 账号目录, expanded (`null` when placeholder).
    pub account_home: Option<String>,
    /// 实例目录, expanded (`null` when placeholder).
    pub instance_dir: Option<String>,
}

/// Alias matching the naming used by `codinghub-core` (`SeatEnvRow`).
pub type SeatEnvRow = SeatEnv;

/// Parsed roster (JS `{mode, fullAccess, verifierMode, members, roleDefs?,
/// subcliConfig, subclis, seatEnvs}`). `mode` is `None` only for the
/// `parseRosterText` entry point when the line is absent.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Roster {
    /// `mode:` value (`S`/`M`), see module docs for defaults.
    pub mode: Option<String>,
    /// `full_access:` (default `true`).
    pub full_access: bool,
    /// Derived/explicit `verifier_mode:`.
    pub verifier_mode: String,
    /// `## 成员` rows.
    pub members: Vec<RosterMember>,
    /// `## 角色定义` blocks (empty when the parse opts exclude them).
    pub role_defs: Vec<RoleDef>,
    /// `## subcli` parameters.
    pub subcli_config: SubcliConfig,
    /// `## subcli` rows.
    pub subclis: Vec<SubcliRow>,
    /// `## 席位环境` rows.
    pub seat_envs: Vec<SeatEnv>,
}

/// Alias matching `codinghub-core` naming (`ParsedRoster`).
pub type ParsedRoster = Roster;

impl Roster {
    /// `mode` with the renderer/`detectProjectMode` fallback (`"M"`).
    pub fn mode_or(&self, default: &str) -> String {
        match &self.mode {
            Some(m) if !m.is_empty() => m.clone(),
            _ => default.to_string(),
        }
    }
    /// Effective mode: parsed value, else `"M"` (JS `mode || 'M'`).
    pub fn effective_mode(&self) -> String {
        self.mode_or("M")
    }
}

// ---------------------------------------------------------------------------
// Small pure helpers (JS lines 22-109)

/// JS `normalizeSeatRuntime(raw)`.
pub fn normalize_seat_runtime(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s == "—" || s == "-" {
        "local".to_string()
    } else {
        s.to_string()
    }
}

/// JS `isLocalSeat(seat)` for a present seat object.
pub fn is_local_seat(seat: &RosterMember) -> bool {
    is_local_runtime(&seat.runtime)
}

/// Runtime-string form of JS `isLocalSeat` (missing runtime counts local).
pub fn is_local_runtime(raw: &str) -> bool {
    let rt = raw.trim().to_lowercase();
    rt.is_empty() || rt == "—" || rt == "-" || rt == "local"
}

/// JS `deriveVerifierMode(members, explicitMode)`: a valid explicit value
/// wins; anything else (including an invalid explicit value) derives from
/// the member list (`standalone` iff a `verifier` position exists).
pub fn derive_verifier_mode(members: &[RosterMember], explicit: Option<&str>) -> String {
    if let Some(explicit) = explicit {
        let norm = explicit.trim().to_lowercase();
        if VALID_VERIFIER_MODES.contains(&norm.as_str()) {
            return norm;
        }
    }
    let has_verifier = members
        .iter()
        .any(|m| member_position(m) == "verifier");
    if has_verifier {
        "standalone".to_string()
    } else {
        "leader".to_string()
    }
}

/// JS `m.position || m.role`.
pub fn member_position(m: &RosterMember) -> String {
    if !m.position.is_empty() {
        m.position.clone()
    } else {
        m.role.clone()
    }
}

/// JS `m.name || m.role`.
pub fn member_name(m: &RosterMember) -> String {
    if !m.name.is_empty() {
        m.name.clone()
    } else {
        m.role.clone()
    }
}

/// Empty-placeholder (`—`/`-`/blank) -> `None`; otherwise the trimmed value.
pub fn empty_placeholder_to_null(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s == "—" || s == "-" {
        None
    } else {
        Some(s.to_string())
    }
}

/// JS `expandTilde(raw, homeDir)`.
pub fn expand_tilde(raw: &str, home_dir: &Path) -> Option<String> {
    let s = empty_placeholder_to_null(raw)?;
    let home = home_dir.to_string_lossy().trim_end_matches('/').to_string();
    if s == "~" {
        if home.is_empty() {
            Some(s)
        } else {
            Some(home)
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if home.is_empty() {
            Some(s)
        } else {
            Some(format!("{home}/{rest}"))
        }
    } else {
        Some(s)
    }
}

/// JS `formatSeatEnvPath(p, homeDir)`: home-relative `~` form, `—` when empty.
pub fn format_seat_env_path(p: &str, home_dir: &Path) -> String {
    let Some(s) = empty_placeholder_to_null(p) else {
        return "—".to_string();
    };
    let home = home_dir.to_string_lossy().trim_end_matches('/').to_string();
    if home.is_empty() {
        return s;
    }
    if s == home {
        return "~".to_string();
    }
    if let Some(rest) = s.strip_prefix(&format!("{home}/")) {
        return format!("~/{rest}");
    }
    s
}

/// JS `isValidSubcliName(name)`.
pub fn is_valid_subcli_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 32 {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-') {
        return false;
    }
    !SUBCLI_RESERVED_NAMES.contains(&name)
}

/// JS `VALID_VERIFIER_MODES.has(norm)`.
pub fn is_valid_verifier_mode(v: &str) -> bool {
    VALID_VERIFIER_MODES.contains(&v.trim().to_lowercase().as_str())
}

// ---------------------------------------------------------------------------
// Project root discovery (JS lines 111-175) + registry/test-guard subsets

/// Thin shell delegating to [`get_registry_path_with_env`] over the process
/// environment: JS `getRegistryPath()` sans the legacy-seed side effect.
pub fn get_registry_path() -> PathBuf {
    get_registry_path_with_env(&crate::test_guard::process_env())
}

/// Explicit-env core for [`get_registry_path`]: env `CODINGHUB_PROJECTS_FILE`,
/// else `MULTI_CLI_PROJECTS_FILE`, else `$HOME/.config/codinghub/projects.json`
/// with `$HOME` taken from `env` (never the process environment).
pub fn get_registry_path_with_env(env: &HashMap<String, String>) -> PathBuf {
    for key in ["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"] {
        if let Some(v) = env.get(key)
            && !v.is_empty() {
                return PathBuf::from(v);
            }
    }
    homedir_with_env(env)
        .join(".config")
        .join("codinghub")
        .join("projects.json")
}

/// Best-effort realpath with ancestor climbing (test-guard `safeRealpath`).
///
/// Public (widened from the scaffold-era `pub(crate)`) because
/// `codinghub-scaffold` consumes it cross-crate via the re-exported
/// `roster` module; semantics unchanged.
pub fn safe_realpath(p: &Path) -> PathBuf {
    let resolved = lexical_resolve(p);
    if let Ok(v) = std::fs::canonicalize(&resolved) {
        return v;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = resolved.clone();
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(real) => {
                let mut out = real;
                for seg in missing.iter().rev() {
                    out.push(seg);
                }
                return out;
            }
            Err(_) => {
                let Some(name) = cur.file_name().map(|s| s.to_os_string()) else {
                    return resolved;
                };
                missing.push(name);
                let Some(parent) = cur.parent().map(Path::to_path_buf) else {
                    return resolved;
                };
                if parent == cur {
                    return resolved;
                }
                cur = parent;
            }
        }
    }
}

/// Realpath-or-resolved (JS roster-internal `safeRealpath`).
fn safe_realpath_simple(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| lexical_resolve(p))
}

/// Normalised registered project dirs from a registry file (JS
/// `readRegistry` -> `normalizeEntry` dir handling; unparseable/missing
/// files degrade to an empty list). Duplicate dirs keep first-seen order.
pub fn read_registry_project_dirs(registry_path: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(registry_path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut by_dir: IndexMap<String, ()> = IndexMap::new();
    if let Some(list) = value.get("projects").and_then(Value::as_array) {
        for item in list {
            let Some(dir_raw) = item.get("dir").and_then(Value::as_str) else {
                continue;
            };
            let dir_trim = dir_raw.trim();
            if dir_trim.is_empty()
                || dir_trim.contains('\0')
                || dir_trim.contains("[object ")
                || !Path::new(dir_trim).is_absolute()
            {
                continue;
            }
            by_dir.insert(lexical_resolve(Path::new(dir_trim)).display().to_string(), ());
        }
    }
    by_dir.keys().map(PathBuf::from).collect()
}

fn is_registered_dir_with_env(
    dir: &Path,
    registry_path: Option<&Path>,
    env: &HashMap<String, String>,
) -> bool {
    let real = safe_realpath_simple(dir);
    let path = registry_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| get_registry_path_with_env(env));
    read_registry_project_dirs(&path)
        .iter()
        .any(|d| safe_realpath_simple(d) == real)
}

/// `ledger/roster.md` existence (JS `hasRoster`).
pub fn has_roster(dir: &Path) -> bool {
    dir.join("ledger").join("roster.md").exists()
}

/// Thin compatibility shell delegating to `crate::test_guard::is_test_mode(None)`
/// (process environment): JS `isTestMode(env)` — `CODINGHUB_TEST=1` or
/// non-empty `NODE_TEST_CONTEXT`, unless `CODINGHUB_TEST_GUARD_DISABLE=1`.
/// The zero-arg signature is the scaffold-era roster API; the explicit-env
/// core is [`is_test_mode_with_env`] / `crate::test_guard::is_test_mode`.
pub fn is_test_mode() -> bool {
    crate::test_guard::is_test_mode(None)
}

/// Explicit-env core re-exported from the test guard: [`crate::test_guard::is_test_mode_with_env`]
/// (`env` is the complete environment map; no process environment is read).
pub fn is_test_mode_with_env(env: &HashMap<String, String>) -> bool {
    crate::test_guard::is_test_mode_with_env(env)
}

fn real_registry_paths_with_env(
    env: &HashMap<String, String>,
    test_real_registry: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let home = homedir_with_env(env);
    if !home.as_os_str().is_empty() {
        out.push(
            home.join(".config")
                .join("codinghub")
                .join("projects.json"),
        );
    }
    if let Some(v) = env.get("CODINGHUB_TEST_REAL_REGISTRY")
        && !v.trim().is_empty() {
            out.push(PathBuf::from(v.trim()));
        }
    if let Some(p) = test_real_registry
        && !p.as_os_str().is_empty() {
            out.push(p.to_path_buf());
        }
    let mut seen = HashSet::new();
    out.retain(|p| seen.insert(safe_realpath(p)));
    out
}

fn list_real_registered_roots_with_env(
    env: &HashMap<String, String>,
    test_real_registry: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for reg in real_registry_paths_with_env(env, test_real_registry) {
        for d in read_registry_project_dirs(&reg) {
            let abs = safe_realpath(&d);
            if !out.contains(&abs) {
                out.push(abs);
            }
        }
    }
    out
}

fn is_real_registered_root_with_env(
    target: &Path,
    env: &HashMap<String, String>,
    test_real_registry: Option<&Path>,
) -> bool {
    let abs = safe_realpath(target);
    list_real_registered_roots_with_env(env, test_real_registry)
        .iter()
        .any(|root| abs == *root || abs.starts_with(root))
}

/// Build the guard env map for the compatibility shell: the process
/// environment, with the explicit `test_mode` / `test_real_registry`
/// overrides applied on top (no process-env read beyond that shell point).
fn compat_guard_env(
    test_mode: Option<bool>,
    test_real_registry: Option<&Path>,
) -> HashMap<String, String> {
    let mut env = crate::test_guard::process_env();
    match test_mode {
        Some(true) => {
            env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
            env.remove("CODINGHUB_TEST_GUARD_DISABLE");
        }
        Some(false) => {
            env.insert("CODINGHUB_TEST_GUARD_DISABLE".to_string(), "1".to_string());
        }
        None => {}
    }
    if let Some(p) = test_real_registry
        && !p.as_os_str().is_empty() {
            env.insert(
                "CODINGHUB_TEST_REAL_REGISTRY".to_string(),
                p.to_string_lossy().to_string(),
            );
        }
    env
}

/// Test-mode write guard, scaffold-era compatibility signature (JS
/// `assertWritableRoot` from `scripts/test-guard.mjs`): in test mode,
/// refuse writes inside a real registered project. Returns
/// `Err(message)` mirroring the JS throw text (the `test_guard` core
/// returns a coded `CoreRpcError` carrying the same message).
/// `test_real_registry` is the `CODINGHUB_TEST_REAL_REGISTRY` injection.
/// Thin shell: delegates to
/// `crate::test_guard::assert_writable_root_with_env` over [`compat_guard_env`].
pub fn assert_writable_root(
    root: &Path,
    op: &str,
    test_mode: Option<bool>,
    test_real_registry: Option<&Path>,
) -> Result<(), String> {
    let env = compat_guard_env(test_mode, test_real_registry);
    assert_writable_root_with_env(root, op, &env)
}

/// Explicit-env core for [`assert_writable_root`]: delegates to
/// `crate::test_guard::assert_writable_root_with_env` (`env` is the complete
/// environment map) and unwraps the error to its message string.
pub fn assert_writable_root_with_env(
    root: &Path,
    op: &str,
    env: &HashMap<String, String>,
) -> Result<(), String> {
    crate::test_guard::assert_writable_root_with_env(root, op, env)
        .map_err(|e| e.message)
}

/// Options for [`find_project_root`] (JS `opts` of `findProjectRoot`).
#[derive(Debug, Clone, Default)]
pub struct FindProjectRootOptions {
    /// JS `registryPath` (default: [`get_registry_path`]).
    pub registry_path: Option<PathBuf>,
    /// JS `scriptDir`: the toolbox `scripts/` directory. `None` skips the
    /// script-parent step (the JS defaults to its own module dir; Rust
    /// callers must name their scripts dir explicitly).
    pub script_dir: Option<PathBuf>,
    /// JS `allowCwdMatchRegistry` (only `mail.mjs` passes `true`).
    pub allow_cwd_match_registry: bool,
    /// JS `opts.cwd` (default: process cwd).
    pub cwd: Option<PathBuf>,
    /// `CODINGHUB_PROJECT_ROOT` value; `None` reads the process env,
    /// `Some("")` means explicitly unset.
    pub env_project_root: Option<String>,
    /// Test-mode override for the env-root guard; `None` reads process env.
    pub test_mode: Option<bool>,
    /// `CODINGHUB_TEST_REAL_REGISTRY` injection for the env-root guard.
    pub test_real_registry: Option<PathBuf>,
}

/// Thin shell delegating to [`find_project_root_with_env`] over the process
/// environment: JS `findProjectRoot(explicitDir, opts)` — explicit dir (must
/// itself hold `ledger/roster.md`), then `CODINGHUB_PROJECT_ROOT`, then the
/// parent of `script_dir` when it is registered, then (opt-in) cwd when
/// registered. Never walks upward looking for `ledger/roster.md`.
pub fn find_project_root(
    explicit_dir: Option<&Path>,
    opts: &FindProjectRootOptions,
) -> Option<PathBuf> {
    find_project_root_with_env(explicit_dir, opts, &crate::test_guard::process_env())
}

/// Explicit-env core for [`find_project_root`]: `env` supplies
/// `CODINGHUB_PROJECT_ROOT` (when `opts.env_project_root` is `None`) and the
/// test-mode / real-registry inputs (when the matching `opts` overrides are
/// `None`); no process environment is read.
pub fn find_project_root_with_env(
    explicit_dir: Option<&Path>,
    opts: &FindProjectRootOptions,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let script_dir_resolved = opts.script_dir.as_ref().map(|p| lexical_resolve(p));
    // JS: explicit only when it is a string whose trim is non-empty.
    let explicit_present = explicit_dir
        .is_some_and(|d| !d.to_string_lossy().trim().is_empty());
    let explicit_raw: Option<PathBuf> = explicit_dir
        .filter(|_| explicit_present)
        .map(lexical_resolve);
    let explicit_is_script_dir = explicit_raw.is_some()
        && script_dir_resolved
            .as_ref()
            .is_some_and(|sd| explicit_raw.as_ref() == Some(sd));
    let explicit = if explicit_is_script_dir {
        None
    } else {
        explicit_raw
    };

    // 1-a explicit root.
    if let Some(exp) = &explicit {
        return if has_roster(exp) { Some(exp.clone()) } else { None };
    }
    // 1-b CODINGHUB_PROJECT_ROOT (skipped when an explicit dir was given,
    // including the scripts-dir legacy form).
    if !explicit_present {
        let env_root = match &opts.env_project_root {
            Some(v) => v.clone(),
            None => env.get("CODINGHUB_PROJECT_ROOT").cloned().unwrap_or_default(),
        };
        let env_root = env_root.trim().to_string();
        if !env_root.is_empty() {
            let env_abs = lexical_resolve(Path::new(&env_root));
            let test = opts
                .test_mode
                .unwrap_or_else(|| crate::test_guard::is_test_mode_with_env(env));
            let guarded = test
                && is_real_registered_root_with_env(
                    &env_abs,
                    env,
                    opts.test_real_registry.as_deref(),
                );
            if !guarded {
                return if has_roster(&env_abs) {
                    Some(env_abs)
                } else {
                    None
                };
            }
        }
    }
    // 2 script parent registered.
    if let Some(script_dir) = &script_dir_resolved
        && script_dir.file_name().and_then(|n| n.to_str()) == Some("scripts")
            && let Some(parent) = script_dir.parent().map(Path::to_path_buf)
                && has_roster(&parent)
                    && is_registered_dir_with_env(&parent, opts.registry_path.as_deref(), env)
                {
                    return Some(parent);
                }
    // 3 cwd registered (mail only).
    if opts.allow_cwd_match_registry {
        let cwd_dir = lexical_resolve(
            opts.cwd
                .as_deref()
                .unwrap_or_else(|| Path::new(".")),
        );
        if has_roster(&cwd_dir)
            && is_registered_dir_with_env(&cwd_dir, opts.registry_path.as_deref(), env)
        {
            return Some(cwd_dir);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// HTML-comment stripping + section classification (JS lines 177-231)

fn split_lines_js(text: &str) -> Vec<String> {
    // String.split(/\r?\n/): split on \n, dropping one trailing \r per
    // terminated line.
    let parts: Vec<&str> = text.split('\n').collect();
    let last = parts.len().saturating_sub(1);
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if i < last {
                p.strip_suffix('\r').unwrap_or(p).to_string()
            } else {
                (*p).to_string()
            }
        })
        .collect()
}

/// Strip HTML comments line-by-line (stateful, multi-line comments),
/// returning `(raw_lines, effective_lines)` like the JS.
pub(crate) fn strip_html_comments_by_line(text: &str) -> (Vec<String>, Vec<String>) {
    let raw_lines = split_lines_js(text);
    let mut effective = Vec::with_capacity(raw_lines.len());
    let mut in_comment = false;
    for line in &raw_lines {
        let mut idx = 0usize;
        let mut eff = String::new();
        while idx < line.len() {
            if in_comment {
                match line[idx..].find("-->") {
                    Some(end) => {
                        in_comment = false;
                        idx += end + 3;
                    }
                    None => {
                        idx = line.len();
                    }
                }
            } else {
                match line[idx..].find("<!--") {
                    Some(start) => {
                        eff.push_str(&line[idx..idx + start]);
                        in_comment = true;
                        idx += start + 4;
                    }
                    None => {
                        eff.push_str(&line[idx..]);
                        break;
                    }
                }
            }
        }
        effective.push(eff);
    }
    (raw_lines, effective)
}

/// Roster section kinds (JS `detectHeadingSection` return strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    /// `members`
    Members,
    /// `subcli`
    Subcli,
    /// `seat_env`
    SeatEnv,
    /// `roleDefs`
    RoleDefs,
    /// `mode`
    Mode,
    /// `other`
    Other,
}

impl SectionKind {
    /// JS string form.
    pub fn as_str(self) -> &'static str {
        match self {
            SectionKind::Members => "members",
            SectionKind::Subcli => "subcli",
            SectionKind::SeatEnv => "seat_env",
            SectionKind::RoleDefs => "roleDefs",
            SectionKind::Mode => "mode",
            SectionKind::Other => "other",
        }
    }
}

fn heading_prefix_ok(rest: &str, prefix_len_bytes: usize) -> bool {
    // (?:\s|$|（|\() after the prefix.
    let after = &rest[prefix_len_bytes..];
    after.is_empty()
        || after.starts_with('（')
        || after.starts_with('(')
        || after.chars().next().is_some_and(char::is_whitespace)
}

/// JS `detectHeadingSection(headingText)`.
pub fn detect_heading_section(heading_text: &str) -> SectionKind {
    let h = heading_text.trim();
    if let Some(rest) = h.strip_prefix("成员")
        && heading_prefix_ok(rest, 0) {
            return SectionKind::Members;
        }
    if h.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("subcli"))
        && heading_prefix_ok(&h[6..], 0)
    {
        return SectionKind::Subcli;
    }
    if let Some(rest) = h.strip_prefix("席位环境")
        && heading_prefix_ok(rest, 0) {
            return SectionKind::SeatEnv;
        }
    if h.contains("角色定义") {
        return SectionKind::RoleDefs;
    }
    if let Some(rest) = h.strip_prefix("模式")
        && heading_prefix_ok(rest, 0) {
            return SectionKind::Mode;
        }
    SectionKind::Other
}

/// Whether a trimmed line is `## <prefix>...` heading (JS
/// `/^##\s+成员(?:\s|$|（|\()/` family), case-insensitive for `subcli`.
pub(crate) fn is_h2_with_prefix(trimmed: &str, prefix: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("##") else {
        return false;
    };
    if rest.is_empty() || !rest.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let heading = rest.trim_start();
    if heading.len() < prefix.len() {
        return false;
    }
    match heading.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(prefix) => {}
        _ => return false,
    }
    heading_prefix_ok(&heading[prefix.len()..], 0)
}

pub(crate) fn h2_heading_text(trimmed: &str) -> Option<String> {
    // /^##\s+(.+?)\s*$/
    let rest = trimmed.strip_prefix("##")?;
    if rest.is_empty() || !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let text = rest.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

pub(crate) fn split_pipe_cells(trimmed: &str) -> Vec<String> {
    let s = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let s = s.strip_suffix('|').unwrap_or(s);
    s.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_dash_cell(c: &str) -> bool {
    !c.is_empty() && c.chars().all(|ch| ch == '-')
}

pub(crate) fn is_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().any(|c| is_dash_cell(c))
        && cells.iter().all(|c| is_dash_cell(c) || c.is_empty())
}

fn find_col(header: &[String], names: &[&str]) -> Option<usize> {
    header.iter().position(|c| names.contains(&c.as_str()))
}

#[derive(Default, Clone, Copy)]
pub(crate) struct MemberColMap {
    pub(crate) name: Option<usize>,
    pub(crate) position: Option<usize>,
    pub(crate) engine: Option<usize>,
    pub(crate) hc_term: Option<usize>,
    pub(crate) native_id: Option<usize>,
    pub(crate) home: Option<usize>,
    pub(crate) space: Option<usize>,
    pub(crate) runtime: Option<usize>,
    pub(crate) status: Option<usize>,
    pub(crate) note: Option<usize>,
    pub(crate) note_is_last: bool,
}

pub(crate) fn build_member_col_map(header: &[String]) -> MemberColMap {
    let note = find_col(header, &["备注"]);
    MemberColMap {
        name: find_col(header, &["名字"]),
        position: find_col(header, &["职位"]),
        engine: find_col(header, &["引擎"]),
        hc_term: find_col(header, &["hc终端", "hc 终端"]),
        native_id: find_col(header, &["原生会话id", "原生会话 id", "会话地址"]),
        home: find_col(header, &["主目录"]),
        space: find_col(header, &["space"]),
        runtime: find_col(header, &["运行归属", "runtime", "Runtime"]),
        status: find_col(header, &["状态"]),
        note,
        note_is_last: note.is_some_and(|n| n + 1 == header.len()),
    }
}

#[derive(Default, Clone, Copy)]
struct SeatEnvColMap {
    name: Option<usize>,
    engine: Option<usize>,
    native_id: Option<usize>,
    account_home: Option<usize>,
    instance_dir: Option<usize>,
}

fn build_seat_env_col_map(header: &[String]) -> SeatEnvColMap {
    SeatEnvColMap {
        name: find_col(header, &["名字"]),
        engine: find_col(header, &["引擎"]),
        native_id: find_col(header, &["原生会话id", "原生会话 id"]),
        account_home: find_col(header, &["账号目录", "账号主目录"]),
        instance_dir: find_col(header, &["实例目录"]),
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct SubcliColMap {
    pub(crate) name: Option<usize>,
    pub(crate) parent_name: Option<usize>,
    pub(crate) parent_term: Option<usize>,
    pub(crate) cli: Option<usize>,
    pub(crate) model: Option<usize>,
    pub(crate) effort: Option<usize>,
    pub(crate) status: Option<usize>,
    pub(crate) note: Option<usize>,
    pub(crate) note_is_last: bool,
}

pub(crate) fn build_subcli_col_map(header: &[String]) -> SubcliColMap {
    let note = find_col(header, &["备注"]);
    SubcliColMap {
        name: find_col(header, &["名字"]),
        parent_name: find_col(header, &["父级名字"]),
        parent_term: find_col(header, &["父级终端"]),
        cli: header.iter().position(|c| c.to_lowercase() == "cli"),
        model: find_col(header, &["模型"]),
        effort: find_col(header, &["思考"]),
        status: find_col(header, &["状态"]),
        note,
        note_is_last: note.is_some_and(|n| n + 1 == header.len()),
    }
}

fn pick_cell(cells: &[String], idx: Option<usize>) -> &str {
    idx.and_then(|i| cells.get(i))
        .map(String::as_str)
        .unwrap_or("")
}

/// JS `parseWorktreeSeedText(raw)`.
pub fn parse_worktree_seed_text(raw: &str) -> Vec<WorktreeSeed> {
    let s = raw.trim();
    if s.is_empty() || s == "—" || s == "-" {
        return Vec::new();
    }
    let mut seeds = Vec::new();
    for part in s.split('·') {
        let item = part.trim();
        if item.is_empty() {
            continue;
        }
        // /^(link|copy)\s+(.+)$/i
        for mode in ["link", "copy"] {
            if item.len() > mode.len()
                && item
                    .get(..mode.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(mode))
                && item[mode.len()..].chars().next().is_some_and(char::is_whitespace)
            {
                let path = item[mode.len()..].trim();
                if !path.is_empty() {
                    seeds.push(WorktreeSeed {
                        mode: mode.to_string(),
                        path: path.to_string(),
                    });
                }
                break;
            }
        }
    }
    seeds
}

/// JS `scanDefaultWorktreeSeeds(repoDir, maxDepth=3)`: node_modules at
/// depth <= maxDepth (no nesting inside a found node_modules).
pub fn scan_default_worktree_seeds(repo_dir: &Path, max_depth: usize) -> Vec<WorktreeSeed> {
    let mut out = Vec::new();
    if !repo_dir.exists() {
        return out;
    }
    fn visit(
        abs_dir: &Path,
        rel_prefix: &str,
        depth: usize,
        max_depth: usize,
        out: &mut Vec<WorktreeSeed>,
    ) {
        if depth >= max_depth {
            return;
        }
        let Ok(entries) = std::fs::read_dir(abs_dir) else {
            return;
        };
        for ent in entries.flatten() {
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            if name == ".git" {
                continue;
            }
            let rel = if rel_prefix.is_empty() {
                name.clone()
            } else {
                format!("{rel_prefix}/{name}")
            };
            if name == "node_modules" {
                out.push(WorktreeSeed {
                    mode: "link".to_string(),
                    path: rel,
                });
                continue;
            }
            if depth + 1 < max_depth {
                visit(&ent.path(), &rel, depth + 1, max_depth, out);
            }
        }
    }
    visit(repo_dir, "", 0, max_depth, &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

// ---------------------------------------------------------------------------
// Engine registry snapshot (engines.json subcli caps at baseline 4678645)

/// `[engine.subcli]` capability (`canSpawn` / `canBeSubcli` / `efforts`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EngineSubcliCap {
    /// May spawn subcli workers.
    pub can_spawn: bool,
    /// May run as a subcli worker.
    pub can_be_subcli: bool,
    /// Allowed effort tiers, when the engine declares them.
    pub efforts: Option<Vec<String>>,
}

/// A minimal engine spec carrying only its optional subcli capability
/// (mirrors the `spec.subcli` reads in JS `resolveEngineSubcliCap`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSpec {
    /// `[engine.subcli]` block when present.
    pub subcli: Option<EngineSubcliCap>,
}

/// Baseline known engine ids from `scripts/engines.json` (JS `hasEngine`).
pub const KNOWN_ENGINE_IDS: &[&str] = &[
    "claude", "codex", "agy", "zcode", "pi", "kimi", "opencode", "omp",
];

/// Env var naming an explicit `engines.json` catalog (JS
/// `resolveRegistryPath` in `scripts/engines.mjs`).
pub const ENGINES_JSON_ENV: &str = "CODINGHUB_ENGINES_JSON";
/// Aliased env var for [`ENGINES_JSON_ENV`].
pub const AGENT_PANEL_ENGINES_JSON_ENV: &str = "AGENT_PANEL_ENGINES_JSON";

fn engines_env_path(env: &HashMap<String, String>, key: &str) -> Option<PathBuf> {
    env.get(key).and_then(|v| {
        let trimmed = v.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

/// Resolves the live `engines.json` catalog path, mirroring
/// `codinghub_engines::spec::resolve_engines_json_path` (this crate does
/// not depend on `codinghub-engines`): 1. `CODINGHUB_ENGINES_JSON` /
/// `AGENT_PANEL_ENGINES_JSON` env override (returned verbatim, so a
/// missing/corrupt override surfaces as a load error), 2. an explicit
/// project `root`'s `scripts/engines.json` when present, 3.
/// `CARGO_MANIFEST_DIR` ancestors (`../scripts/`, `../../scripts/`),
/// 4. `current_exe()` ancestors (`scripts/engines.json`,
/// `share/codinghub/scripts/engines.json`), 5. `$XDG_DATA_HOME` and
/// `$HOME/.local/share` install locations.
pub fn resolve_engines_json_path(root: Option<&Path>) -> Option<PathBuf> {
    resolve_engines_json_path_with_env(root, &crate::test_guard::process_env())
}

/// Explicit-env core for [`resolve_engines_json_path`].
pub fn resolve_engines_json_path_with_env(
    root: Option<&Path>,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    if let Some(p) = engines_env_path(env, ENGINES_JSON_ENV)
        .or_else(|| engines_env_path(env, AGENT_PANEL_ENGINES_JSON_ENV))
    {
        return Some(p);
    }
    if let Some(root) = root {
        let cand = root.join("scripts").join("engines.json");
        if cand.is_file() {
            return Some(cand);
        }
    }
    if let Some(manifest_dir) = engines_env_path(env, "CARGO_MANIFEST_DIR") {
        for rel in ["../scripts/engines.json", "../../scripts/engines.json"] {
            let cand = manifest_dir.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut roots = vec![exe.clone()];
        if let Ok(canon) = std::fs::canonicalize(&exe)
            && canon != exe
        {
            roots.push(canon);
        }
        for root in roots {
            for anc in root.ancestors() {
                let direct = anc.join("scripts").join("engines.json");
                if direct.is_file() {
                    return Some(direct);
                }
                let shared = anc
                    .join("share")
                    .join("codinghub")
                    .join("scripts")
                    .join("engines.json");
                if shared.is_file() {
                    return Some(shared);
                }
            }
        }
    }
    if let Some(xdg) = engines_env_path(env, "XDG_DATA_HOME") {
        let cand = xdg
            .join("codinghub")
            .join("scripts")
            .join("engines.json");
        if cand.is_file() {
            return Some(cand);
        }
    }
    if let Some(home) = engines_env_path(env, "HOME") {
        let cand = home
            .join(".local")
            .join("share")
            .join("codinghub")
            .join("scripts")
            .join("engines.json");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn catalog_subcli_bool(
    sub: &serde_json::Map<String, Value>,
    key: &str,
    source: &Path,
    engine_id: &str,
) -> anyhow::Result<bool> {
    match sub.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => anyhow::bail!(
            "engines.json catalog {}: engines.{engine_id}.subcli.{key} must be a boolean",
            source.display()
        ),
    }
}

fn engine_specs_from_catalog_value(
    value: &Value,
    source: &Path,
) -> anyhow::Result<IndexMap<String, EngineSpec>> {
    let engines = value
        .get("engines")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "engines.json catalog {} must contain an \"engines\" object",
                source.display()
            )
        })?;
    let mut out: IndexMap<String, EngineSpec> = IndexMap::new();
    for (id, spec_value) in engines {
        let spec_obj = spec_value.as_object().ok_or_else(|| {
            anyhow::anyhow!(
                "engines.json catalog {}: engines.{id} must be an object",
                source.display()
            )
        })?;
        let subcli = match spec_obj.get("subcli") {
            None | Some(Value::Null) => None,
            Some(sub_value) => {
                let sub = sub_value.as_object().ok_or_else(|| {
                    anyhow::anyhow!(
                        "engines.json catalog {}: engines.{id}.subcli must be an object",
                        source.display()
                    )
                })?;
                let can_spawn = catalog_subcli_bool(sub, "canSpawn", source, id)?;
                let can_be_subcli = catalog_subcli_bool(sub, "canBeSubcli", source, id)?;
                let efforts = match sub.get("efforts") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(items)) => {
                        let mut list = Vec::with_capacity(items.len());
                        for item in items {
                            let s = item.as_str().ok_or_else(|| {
                                anyhow::anyhow!(
                                    "engines.json catalog {}: engines.{id}.subcli.efforts entries must be strings",
                                    source.display()
                                )
                            })?;
                            list.push(s.to_string());
                        }
                        Some(list)
                    }
                    Some(_) => {
                        anyhow::bail!(
                            "engines.json catalog {}: engines.{id}.subcli.efforts must be an array",
                            source.display()
                        );
                    }
                };
                Some(EngineSubcliCap {
                    can_spawn,
                    can_be_subcli,
                    efforts,
                })
            }
        };
        out.insert(id.clone(), EngineSpec { subcli });
    }
    Ok(out)
}

/// Loads engine specs from an explicit `engines.json` catalog file
/// (deterministic entry point for tests/callers with a known catalog).
/// Any read/parse/shape failure is a clear error naming the file —
/// a found-but-corrupt catalog never silently falls back (C1414 #6).
pub fn load_engine_specs_from_catalog(
    path: &Path,
) -> anyhow::Result<IndexMap<String, EngineSpec>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        anyhow::anyhow!("failed to read engines.json catalog {}: {e}", path.display())
    })?;
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!("failed to parse engines.json catalog {}: {e}", path.display())
    })?;
    if !value.is_object() {
        anyhow::bail!(
            "engines.json catalog {} must be a JSON object",
            path.display()
        );
    }
    engine_specs_from_catalog_value(&value, path)
}

/// Loads engine specs from `<root>/scripts/engines.json`. A missing
/// file under an explicit root is a clear error (unlike discovery,
/// which may legitimately find no catalog and fall back to baseline).
pub fn load_engine_specs_from_root(
    root: &Path,
) -> anyhow::Result<IndexMap<String, EngineSpec>> {
    let path = root.join("scripts").join("engines.json");
    if !path.is_file() {
        anyhow::bail!(
            "engines.json catalog not found under explicit root: {}",
            path.display()
        );
    }
    load_engine_specs_from_catalog(&path)
}

/// Loads the live catalog resolved by [`resolve_engines_json_path`]
/// (optionally under an explicit `root`), returning the catalog path
/// when one was found. No file found → baseline snapshot. Found but
/// corrupt/unparseable → `Err` (never a silent baseline fallback).
pub fn load_live_engine_specs(
    root: Option<&Path>,
) -> anyhow::Result<(IndexMap<String, EngineSpec>, Option<PathBuf>)> {
    match resolve_engines_json_path(root) {
        Some(path) => Ok((load_engine_specs_from_catalog(&path)?, Some(path))),
        None => Ok((baseline_engine_specs(), None)),
    }
}

/// Fallible form of [`default_engine_specs`]: live catalog specs when
/// found, baseline when none is found, `Err` when a found catalog is
/// corrupt/unparseable.
pub fn try_default_engine_specs() -> anyhow::Result<IndexMap<String, EngineSpec>> {
    Ok(load_live_engine_specs(None)?.0)
}

/// Process-wide cache of a successfully loaded live catalog (`None`
/// when no catalog file exists or the found catalog is corrupt — the
/// fallible loaders above surface the corrupt case explicitly).
static LIVE_ENGINE_SPECS: LazyLock<Option<IndexMap<String, EngineSpec>>> =
    LazyLock::new(|| match load_live_engine_specs(None) {
        Ok((specs, Some(_))) => Some(specs),
        _ => None,
    });

/// JS `hasEngine(engine)`: the live `engines.json` catalog when one
/// was found and parsed, otherwise the baseline snapshot ids.
pub fn has_engine(engine: &str) -> bool {
    if engine.is_empty() {
        return false;
    }
    match &*LIVE_ENGINE_SPECS {
        Some(live) => live.contains_key(engine),
        None => KNOWN_ENGINE_IDS.contains(&engine),
    }
}

/// Engine specs from the live `scripts/engines.json` catalog when one
/// is found and valid (cached process-wide), otherwise the baked-in
/// baseline snapshot ([`baseline_engine_specs`]). Use
/// [`try_default_engine_specs`] to surface a corrupt catalog as an
/// error instead of the baseline fallback.
pub fn default_engine_specs() -> IndexMap<String, EngineSpec> {
    match &*LIVE_ENGINE_SPECS {
        Some(live) => live.clone(),
        None => baseline_engine_specs(),
    }
}

/// Baked-in snapshot of `scripts/engines.json` `[engine.subcli]`
/// blocks at the baseline commit. Effort lists are the live registry
/// values (they differ from the roster fallback-only defaults for
/// `pi`/`omp`/`opencode`).
pub fn baseline_engine_specs() -> IndexMap<String, EngineSpec> {
    let cap = |can_spawn: bool, can_be: bool, efforts: Option<&[&str]>| EngineSpec {
        subcli: Some(EngineSubcliCap {
            can_spawn,
            can_be_subcli: can_be,
            efforts: efforts.map(|list| list.iter().map(|s| s.to_string()).collect()),
        }),
    };
    let mut m: IndexMap<String, EngineSpec> = IndexMap::new();
    m.insert("claude".to_string(), cap(true, false, None));
    m.insert("codex".to_string(), cap(true, false, None));
    m.insert("agy".to_string(), cap(true, false, None));
    m.insert("zcode".to_string(), cap(false, false, None));
    m.insert(
        "pi".to_string(),
        cap(
            false,
            true,
            Some(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        ),
    );
    m.insert("kimi".to_string(), cap(false, false, None));
    m.insert(
        "opencode".to_string(),
        cap(
            false,
            true,
            Some(&["minimal", "low", "medium", "high", "xhigh", "max"]),
        ),
    );
    m.insert(
        "omp".to_string(),
        cap(
            false,
            true,
            Some(&[
                "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
            ]),
        ),
    );
    m
}

// ---------------------------------------------------------------------------
// parseRosterContent (JS lines 324-719)

/// Options for [`parse_roster_content`] (JS `opts` of `parseRosterContent`
/// plus explicit `home_dir` / engine-registry overrides). Defaults match
/// the JS destructuring defaults: include human, no engine requirement,
/// default mode `S`, no paren stripping, no role-defs.
#[derive(Debug, Clone)]
pub struct ParseRosterOptions {
    /// Include the `human` row (default `true`).
    pub include_human: bool,
    /// Drop members whose engine is unknown (default `false`).
    pub require_engine: bool,
    /// Mode when no `mode:` line exists (JS default `Some("S")`;
    /// `parseRosterText` uses `None`).
    pub default_mode: Option<String>,
    /// Strip `（...）` suffixes from address cells (default `false`).
    pub strip_parens: bool,
    /// Parse `## 角色定义` blocks (default `false`).
    pub include_role_defs: bool,
    /// Home dir for `~` expansion (default: `$HOME`).
    pub home_dir: Option<PathBuf>,
    /// Known-engine override for `require_engine`; `None` uses
    /// [`has_engine`] (live catalog when found, else the baseline
    /// snapshot ids). Passing an explicit list keeps parsing
    /// deterministic regardless of any on-disk catalog.
    pub known_engines: Option<Vec<String>>,
}

impl Default for ParseRosterOptions {
    fn default() -> Self {
        Self {
            include_human: true,
            require_engine: false,
            default_mode: Some("S".to_string()),
            strip_parens: false,
            include_role_defs: false,
            home_dir: None,
            known_engines: None,
        }
    }
}

impl ParseRosterOptions {
    /// Options used by `initializer/src/render.mjs::parseRosterText`.
    pub fn for_render_text() -> Self {
        Self {
            include_human: false,
            require_engine: true,
            default_mode: None,
            strip_parens: true,
            include_role_defs: true,
            home_dir: None,
            known_engines: None,
        }
    }
    fn engine_known(&self, engine: &str) -> bool {
        match &self.known_engines {
            Some(list) => list.iter().any(|e| e == engine),
            None => has_engine(engine),
        }
    }
}

fn strip_fullwidth_paren(s: &str) -> String {
    // String.replace(/（.*）/, '') — first （ through last ） on the line.
    if let Some(start) = s.find('（')
        && let Some(end_rel) = s[start..].rfind('）') {
            let end = start + end_rel + '）'.len_utf8();
            let mut out = String::with_capacity(s.len());
            out.push_str(&s[..start]);
            out.push_str(&s[end..]);
            return out.trim().to_string();
        }
    s.trim().to_string()
}

fn paren_or_dash(s: &str) -> String {
    let v = strip_fullwidth_paren(s);
    if v.is_empty() {
        "—".to_string()
    } else {
        v
    }
}

fn paren_or_none(s: &str) -> Option<String> {
    let v = strip_fullwidth_paren(s);
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

pub(crate) fn cell_at(cells: &[String], i: usize) -> &str {
    cells.get(i).map(String::as_str).unwrap_or("")
}

fn join_rest(cells: &[String], from: usize) -> String {
    if from >= cells.len() {
        String::new()
    } else {
        cells[from..].join(" | ")
    }
}

fn parse_legacy_member_row(
    raw_line: &str,
    raw_cells: &[String],
    opts: &ParseRosterOptions,
) -> Option<RosterMember> {
    if opts.strip_parens {
        if raw_cells.len() < 5 {
            return None;
        }
        let role = cell_at(raw_cells, 0);
        let engine = cell_at(raw_cells, 1);
        let c3 = cell_at(raw_cells, 2);
        let c4 = cell_at(raw_cells, 3);
        let c5 = cell_at(raw_cells, 4);
        let c6 = cell_at(raw_cells, 5);
        let c7 = cell_at(raw_cells, 6);
        if role == "职位" || is_dash_cell(role) || role.is_empty() || role == "human" {
            return None;
        }
        if opts.require_engine && !opts.engine_known(engine) {
            return None;
        }
        let (hc_term, native_id, home, space, status, note);
        if raw_cells.len() >= 8 {
            hc_term = c3.to_string();
            native_id = c4.to_string();
            home = Some(c5.to_string());
            space = Some(c6.to_string());
            status = c7.to_string();
            note = join_rest(raw_cells, 7);
        } else if raw_cells.len() >= 7 {
            hc_term = c3.to_string();
            native_id = c4.to_string();
            home = Some(c5.to_string());
            status = c6.to_string();
            let rest = join_rest(raw_cells, 7);
            note = if !rest.is_empty() { rest } else { c7.to_string() };
            space = None;
        } else if raw_cells.len() >= 6 {
            hc_term = c3.to_string();
            native_id = c4.to_string();
            status = c5.to_string();
            let rest = join_rest(raw_cells, 6);
            note = if !rest.is_empty() { rest } else { c6.to_string() };
            home = None;
            space = None;
        } else {
            native_id = c3.to_string();
            status = c4.to_string();
            let rest = join_rest(raw_cells, 5);
            note = if !rest.is_empty() { rest } else { c5.to_string() };
            hc_term = "—".to_string();
            home = None;
            space = None;
        }
        return Some(RosterMember {
            role: role.to_string(),
            name: role.to_string(),
            position: role.to_string(),
            engine: Some(engine.to_string()),
            hc_term: Some(paren_or_dash(&hc_term)),
            native_id: Some(paren_or_dash(&native_id)),
            home: home.as_deref().and_then(paren_or_none),
            // JS: String(home||'').replace(...).trim() || null — home None maps to None.
            space: space.as_deref().and_then(paren_or_none),
            runtime: "local".to_string(),
            status: Some(status),
            note,
        });
    }

    // Non-strip branch: cellsWithEdge = raw.split('|') trimmed; slice(1,-1).
    let cells_with_edge: Vec<String> =
        raw_line.split('|').map(|c| c.trim().to_string()).collect();
    if cells_with_edge.len() < 6 {
        return None;
    }
    let seg: Vec<String> = cells_with_edge[1..cells_with_edge.len() - 1].to_vec();
    let role = cell_at(&seg, 0).to_string();
    let engine = cell_at(&seg, 1).to_string();
    let mut hc_term = cell_at(&seg, 2).to_string();
    let mut native_id = cell_at(&seg, 3).to_string();
    let c5 = cell_at(&seg, 4).to_string();
    let c6 = cell_at(&seg, 5).to_string();
    let c7 = cell_at(&seg, 6).to_string();
    let rest_from = 7usize;
    if role.is_empty() || role == "职位" || is_dash_cell(&role) || role == "human" {
        if role == "human" && opts.include_human {
            return Some(RosterMember {
                role: "human".to_string(),
                name: "human".to_string(),
                position: "human".to_string(),
                engine: None,
                hc_term: None,
                native_id: None,
                home: None,
                space: None,
                runtime: "local".to_string(),
                status: None,
                note: join_rest(&seg, rest_from),
            });
        }
        return None;
    }
    if opts.require_engine && !opts.engine_known(&engine) {
        return None;
    }
    let (home, space, status, note);
    if cells_with_edge.len() >= 10 {
        home = Some(c5.clone());
        space = Some(c6.clone());
        status = c7.clone();
        note = join_rest(&seg, rest_from);
    } else if cells_with_edge.len() >= 9 {
        home = Some(c5.clone());
        status = c6.clone();
        let rest = join_rest(&seg, rest_from);
        note = if !rest.is_empty() { rest } else { c7.clone() };
        space = None;
    } else if cells_with_edge.len() >= 8 {
        status = c5.clone();
        let rest = join_rest(&seg, rest_from);
        note = if !rest.is_empty() { rest } else { c6.clone() };
        home = None;
        space = None;
    } else {
        // JS: [nativeId, status, note] = [hcTerm, nativeId, c5||''] then hcTerm='—'
        native_id = hc_term.clone();
        status = cell_at(&seg, 3).to_string();
        note = c5.clone();
        hc_term = "—".to_string();
        home = None;
        space = None;
    }
    Some(RosterMember {
        role: role.clone(),
        name: role.clone(),
        position: role.clone(),
        engine: Some(engine),
        hc_term: Some(hc_term),
        native_id: Some(native_id),
        home,
        space,
        runtime: "local".to_string(),
        status: Some(status),
        note,
    })
}

fn has_ascii_key_prefix(s: &str, key: &str) -> bool {
    // Byte-length prefix test via get() so multi-byte headings can never
    // panic on a non-char-boundary slice.
    if s.len() < key.len() + 1 {
        return false;
    }
    match s.get(..key.len()) {
        Some(head) => {
            head.eq_ignore_ascii_case(key)
                && s.get(key.len()..key.len() + 1) == Some(":")
        }
        None => false,
    }
}

fn config_u32_value(trimmed: &str, key: &str) -> Option<Option<u32>> {
    // /^key:\s*(\d+)\s*$/i on the trimmed line; outer None = key absent,
    // inner None = key present but value not a positive integer literal.
    if !has_ascii_key_prefix(trimmed, key) {
        return None;
    }
    let rest = trimmed[key.len() + 1..].trim();
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return Some(None);
    }
    Some(rest.parse::<u32>().ok())
}

fn config_kv<'a>(trimmed: &'a str, key: &str) -> Option<&'a str> {
    // /^key:\s*(.*)$/i — `key` is passed without the colon.
    if !has_ascii_key_prefix(trimmed, key) {
        return None;
    }
    Some(trimmed[key.len() + 1..].trim_start())
}

fn dash_field<'a>(trimmed: &'a str, field: &str) -> Option<&'a str> {
    // /^-\s+field:\s*(.*)$/ — JS uses \s* after '-': `^-\s+model:` in
    // roster.mjs is actually /^-\s+model:\s*(.*)$/ (\s+ required).
    let rest = trimmed.strip_prefix('-')?;
    if rest.is_empty() || !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    config_kv(rest.trim_start(), field)
}

/// Thin shell delegating to [`parse_roster_content_with_env`] over the
/// process environment: shared pure parse kernel (JS `parseRosterContent`).
pub fn parse_roster_content(text: &str, opts: &ParseRosterOptions) -> Roster {
    parse_roster_content_with_env(text, opts, &crate::test_guard::process_env())
}

/// Explicit-env core for [`parse_roster_content`]: `~` expansion uses
/// `opts.home_dir` when set/non-empty, else `$HOME` from `env` (never the
/// process environment beyond the thin shell above).
pub fn parse_roster_content_with_env(
    text: &str,
    opts: &ParseRosterOptions,
    env: &HashMap<String, String>,
) -> Roster {
    let home_dir = match &opts.home_dir {
        Some(p) if !p.as_os_str().is_empty() => p.clone(),
        _ => homedir_with_env(env),
    };
    let (_raw_lines, effective_lines) = strip_html_comments_by_line(text);

    // Mode / full_access / verifier_mode scalar lines (first match wins,
    // anchored at line start exactly like the JS multiline regexes).
    let mut mode: Option<String> = None;
    let mut full_access = true;
    let mut vm_raw: Option<String> = None;
    for line in &effective_lines {
        if mode.is_none()
            && let Some(rest) = line.strip_prefix("mode:") {
                let v = rest.trim();
                // /^mode:\s*([SM])\s*$/ — the whole rest is one char.
                if v == "S" || v == "M" {
                    mode = Some(v.to_string());
                }
            }
        if vm_raw.is_none()
            && let Some(rest) = line.strip_prefix("verifier_mode:") {
                let v = rest.trim();
                if !v.is_empty()
                    && v.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    vm_raw = Some(v.to_lowercase());
                }
            }
    }
    // full_access first-match pass (kept separate for clarity).
    for line in &effective_lines {
        if let Some(rest) = line.strip_prefix("full_access:") {
            let v = rest.trim();
            if v == "true" || v == "false" {
                full_access = v == "true";
                break;
            }
        }
    }
    if mode.is_none() {
        mode = opts.default_mode.clone();
    }

    let has_members_heading = effective_lines
        .iter()
        .any(|l| is_h2_with_prefix(l.trim(), "成员"));

    let mut members: Vec<RosterMember> = Vec::new();
    let mut role_defs: Vec<RoleDef> = Vec::new();
    let mut subclis: Vec<SubcliRow> = Vec::new();
    let mut seat_envs: Vec<SeatEnv> = Vec::new();
    let mut subcli_config = default_subcli_config();
    let mut rate_limit_configured = false;

    let mut section = SectionKind::Other;
    let mut at_top = true;
    let mut cur_def: Option<RoleDef> = None;
    let mut member_header: Option<(bool, MemberColMap)> = None;
    let mut subcli_col_map: Option<SubcliColMap> = None;
    let mut seat_env_col_map: Option<SeatEnvColMap> = None;

    for eff in &effective_lines {
        let trimmed = eff.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(heading) = h2_heading_text(trimmed) {
            section = detect_heading_section(&heading);
            at_top = false;
            if section == SectionKind::Members {
                member_header = None;
            }
            if section == SectionKind::Subcli {
                subcli_col_map = None;
            }
            if section == SectionKind::SeatEnv {
                seat_env_col_map = None;
            }
            continue;
        }

        if section == SectionKind::SeatEnv {
            if !trimmed.starts_with('|') {
                continue;
            }
            let cells = split_pipe_cells(trimmed);
            if is_separator_row(&cells) {
                continue;
            }
            if seat_env_col_map.is_none() {
                if cells.iter().any(|c| c == "名字" || c == "引擎") {
                    seat_env_col_map = Some(build_seat_env_col_map(&cells));
                }
                continue;
            }
            let col = seat_env_col_map.unwrap();
            let name = pick_cell(&cells, col.name).trim().to_string();
            if name.is_empty() || name == "名字" || is_dash_cell(&name) {
                continue;
            }
            let engine_raw = pick_cell(&cells, col.engine).trim();
            let engine = if engine_raw.is_empty() {
                "—".to_string()
            } else {
                engine_raw.to_string()
            };
            let native_raw = pick_cell(&cells, col.native_id).trim();
            let native_id = if native_raw.is_empty() {
                "—".to_string()
            } else {
                native_raw.to_string()
            };
            seat_envs.push(SeatEnv {
                name,
                engine,
                native_id,
                account_home: expand_tilde(pick_cell(&cells, col.account_home), &home_dir),
                instance_dir: expand_tilde(pick_cell(&cells, col.instance_dir), &home_dir),
            });
            continue;
        }

        if section == SectionKind::RoleDefs {
            if !opts.include_role_defs {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("###")
                && !rest.is_empty() && rest.chars().next().is_some_and(char::is_whitespace) {
                    if let Some(def) = cur_def.take() {
                        role_defs.push(def);
                    }
                    cur_def = Some(RoleDef {
                        role: rest.trim().to_string(),
                        model: String::new(),
                        write: Vec::new(),
                    });
                    continue;
                }
            if let Some(v) = dash_field(trimmed, "model")
                && let Some(def) = cur_def.as_mut() {
                    def.model = v.trim().to_string();
                }
            if let Some(v) = dash_field(trimmed, "write")
                && let Some(def) = cur_def.as_mut() {
                    def.write = v
                        .split('·')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            continue;
        }

        if section == SectionKind::Subcli {
            let mut handled = true;
                    if let Some(v) = config_u32_value(trimmed, "max_running") {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.max_running = n;
                            }
                    } else if let Some(v) = config_u32_value(trimmed, "timeout_minutes") {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.timeout_minutes = n;
                            }
                    } else if let Some(v) = config_u32_value(trimmed, "stall_minutes") {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.stall_minutes = n;
                            }
                    } else if let Some(v) = config_u32_value(trimmed, "max_attempts") {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.max_attempts = n;
                            }
                    } else if let Some(v) =
                        config_u32_value(trimmed, "rate_limit_wait_seconds")
                    {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.rate_limit_wait_seconds = Some(n);
                                rate_limit_configured = true;
                            }
                    } else if let Some(v) = config_u32_value(trimmed, "max_write") {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.max_write = n;
                            }
                    } else if let Some(v) = config_u32_value(trimmed, "gc_days") {
                        if let Some(n) = v
                            && n > 0 {
                                subcli_config.gc_days = n;
                            }
                    } else if let Some(v) = config_kv(trimmed, "worktree_seed") {
                        subcli_config.worktree_seed = parse_worktree_seed_text(v);
                    } else if let Some(v) = config_kv(trimmed, "worktree_setup") {
                        let val = v.trim();
                        if !val.is_empty() && val != "—" && val != "-" {
                            subcli_config.worktree_setup = Some(val.to_string());
                        }
                    } else if let Some(v) = config_kv(trimmed, "worktree_teardown") {
                        let val = v.trim();
                        if !val.is_empty() && val != "—" && val != "-" {
                            subcli_config.worktree_teardown = Some(val.to_string());
                        }
                    } else if let Some(v) = config_kv(trimmed, "backend") {
                        let val = v.trim();
                        let mut parts = val.split_whitespace();
                        if let (Some(tok), None) = (parts.next(), parts.next()) {
                            let low = tok.to_lowercase();
                            if low == "herdr" || low == "tmux" {
                                subcli_config.backend = Some(low);
                            }
                        }
                    } else {
                        handled = false;
                    }
            if handled {
                continue;
            }
            if !trimmed.starts_with('|') {
                continue;
            }
            let cells = split_pipe_cells(trimmed);
            if is_separator_row(&cells) {
                continue;
            }
            if subcli_col_map.is_none() {
                if cells.iter().any(|c| c == "名字" || c == "父级名字")
                    || cells.iter().any(|c| c.to_lowercase() == "cli")
                {
                    subcli_col_map = Some(build_subcli_col_map(&cells));
                }
                continue;
            }
            let col = subcli_col_map.unwrap();
            let name = pick_cell(&cells, col.name).to_string();
            if name.is_empty() || name == "名字" || is_dash_cell(&name) {
                continue;
            }
            let raw_effort = pick_cell(&cells, col.effort);
            let effort = if raw_effort == "—" {
                String::new()
            } else {
                raw_effort.to_string()
            };
            let note = match col.note {
                Some(idx) if col.note_is_last => join_rest(&cells, idx),
                Some(idx) => cell_at(&cells, idx).to_string(),
                None => String::new(),
            };
            subclis.push(SubcliRow {
                name,
                parent_name: pick_cell(&cells, col.parent_name).to_string(),
                parent_term: pick_cell(&cells, col.parent_term).to_string(),
                cli: pick_cell(&cells, col.cli).to_string(),
                model: pick_cell(&cells, col.model).to_string(),
                effort,
                status: pick_cell(&cells, col.status).to_string(),
                note,
            });
            continue;
        }

        let allow_member_table = if has_members_heading {
            section == SectionKind::Members
        } else {
            at_top || section == SectionKind::Mode
        };
        if !allow_member_table || !trimmed.starts_with('|') {
            continue;
        }
        let raw_cells = split_pipe_cells(trimmed);
        if is_separator_row(&raw_cells) {
            continue;
        }
        if member_header.is_none() {
            let is_header = cell_at(&raw_cells, 0) == "名字"
                || cell_at(&raw_cells, 0) == "职位"
                || (raw_cells.iter().any(|c| c == "名字")
                    && raw_cells.iter().any(|c| c == "引擎"))
                || (raw_cells.iter().any(|c| c == "职位")
                    && raw_cells.iter().any(|c| c == "引擎"));
            if is_header {
                let is_legacy = cell_at(&raw_cells, 0) == "职位"
                    && !raw_cells.iter().any(|c| c == "名字")
                    && cell_at(&raw_cells, 1) == "引擎";
                member_header = Some((is_legacy, build_member_col_map(&raw_cells)));
                continue;
            }
        }
        let is_legacy = member_header.map(|(legacy, _)| legacy).unwrap_or(true);
        if is_legacy || member_header.is_none() {
            if let Some(m) = parse_legacy_member_row(trimmed, &raw_cells, opts) {
                members.push(m);
            }
            continue;
        }
        let col = member_header.unwrap().1;
        let name = match col.name {
            Some(i) => cell_at(&raw_cells, i).to_string(),
            None => match col.position {
                Some(i) => cell_at(&raw_cells, i).to_string(),
                None => String::new(),
            },
        };
        let position = match col.position {
            Some(i) => {
                if i < raw_cells.len() {
                    raw_cells[i].clone()
                } else {
                    name.clone()
                }
            }
            None => name.clone(),
        };
        if name.is_empty() || name == "名字" || name == "职位" || is_dash_cell(&name) {
            continue;
        }
        let note = match col.note {
            Some(idx) if col.note_is_last => join_rest(&raw_cells, idx),
            Some(idx) => cell_at(&raw_cells, idx).to_string(),
            None => String::new(),
        };
        if name == "human" {
            if opts.include_human {
                members.push(RosterMember {
                    role: "human".to_string(),
                    name: "human".to_string(),
                    position: if position.is_empty() {
                        "human".to_string()
                    } else {
                        position.clone()
                    },
                    engine: None,
                    hc_term: None,
                    native_id: None,
                    home: None,
                    space: None,
                    runtime: "local".to_string(),
                    status: None,
                    note,
                });
            }
            continue;
        }
        let engine = pick_cell(&raw_cells, col.engine).to_string();
        if opts.require_engine && !opts.engine_known(&engine) {
            continue;
        }
        let mut hc_term = match col.hc_term {
            Some(i) if i < raw_cells.len() => raw_cells[i].clone(),
            _ => "—".to_string(),
        };
        let mut native_id = match col.native_id {
            Some(i) if i < raw_cells.len() => raw_cells[i].clone(),
            _ => "—".to_string(),
        };
        let mut home = match col.home {
            Some(i) if i < raw_cells.len() => Some(raw_cells[i].clone()),
            _ => None,
        };
        let mut space = match col.space {
            Some(i) if i < raw_cells.len() => Some(raw_cells[i].clone()),
            _ => None,
        };
        let mut raw_runtime = pick_cell(&raw_cells, col.runtime).to_string();
        let status = pick_cell(&raw_cells, col.status).to_string();
        if opts.strip_parens {
            hc_term = paren_or_dash(&hc_term);
            native_id = paren_or_dash(&native_id);
            home = home.as_deref().and_then(paren_or_none);
            space = space.as_deref().and_then(paren_or_none);
            raw_runtime = strip_fullwidth_paren(&raw_runtime);
        }
        let runtime = normalize_seat_runtime(&raw_runtime);
        members.push(RosterMember {
            role: name.clone(),
            name,
            position,
            engine: Some(engine),
            hc_term: Some(hc_term),
            native_id: Some(native_id),
            home,
            space,
            runtime,
            status: Some(status),
            note,
        });
    }

    if let Some(def) = cur_def.take() {
        role_defs.push(def);
    }
    if !rate_limit_configured {
        subcli_config.rate_limit_wait_seconds = None;
    }
    let verifier_mode = derive_verifier_mode(&members, vm_raw.as_deref());

    Roster {
        mode,
        full_access,
        verifier_mode,
        members,
        role_defs,
        subcli_config,
        subclis,
        seat_envs,
    }
}

/// JS `parseRoster(root, opts)`: read `<root>/ledger/roster.md` with
/// human included, no engine requirement, default mode `S` (or `M` when
/// `default_mode_m` is true — JS: `opts.defaultMode === 'M'`).
pub fn parse_roster(root: &Path) -> anyhow::Result<Roster> {
    parse_roster_with_options(root, &ParseRosterOptions::default())
}

/// Thin shell delegating to [`parse_roster_with_options_with_env`] over the
/// process environment: [`parse_roster`] with explicit parse options.
pub fn parse_roster_with_options(
    root: &Path,
    opts: &ParseRosterOptions,
) -> anyhow::Result<Roster> {
    parse_roster_with_options_with_env(root, opts, &crate::test_guard::process_env())
}

/// Explicit-env core for [`parse_roster_with_options`]: `~` expansion home
/// resolution follows [`parse_roster_content_with_env`] against `env`.
pub fn parse_roster_with_options_with_env(
    root: &Path,
    opts: &ParseRosterOptions,
    env: &HashMap<String, String>,
) -> anyhow::Result<Roster> {
    let path = root.join("ledger").join("roster.md");
    let text = std::fs::read_to_string(&path)?;
    Ok(parse_roster_content_with_env(&text, opts, env))
}

/// JS `isMemberPaused(root, member)`.
pub fn is_member_paused(root: Option<&Path>, member: &RosterMember) -> bool {
    let status = member.status.as_deref().unwrap_or("");
    let low = status.to_lowercase();
    if status.contains('⏸') || low.contains("pause") || low.contains("hold") {
        return true;
    }
    if let Some(root) = root
        && !member.role.is_empty() {
            if root
                .join("work")
                .join("status")
                .join(format!("{}.hold", member.role))
                .exists()
            {
                return true;
            }
            if root
                .join("work")
                .join("runtime")
                .join(format!("{}.hold", member.role))
                .exists()
            {
                return true;
            }
        }
    false
}

// ---------------------------------------------------------------------------
// Contract-closed helpers (JS roster.mjs lines 732-827)

static PLACEHOLDER_LINE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^(?:[-*+>]\s*)?[（(]?\s*(?:待(?:填|填写|补|补充|定|验收|结论|完成|确认)?|待[^\n。]*?(?:填写|补充|验收|确认)|todo|tbd|n/a|暂无|无|—+|–|-+|\.{3,}|/)\s*[）)]?\s*[。.]?$",
    )
    .unwrap()
});
static TRAILING_PLACEHOLDER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(?:[:：|]\s*)?(?:待验收|待填写|待补充|待确认|待结论|待完成|待填|待补|待定|待|tbd|todo|n/a|暂无|—+|–|-+)\s*[。.]?\s*$",
    )
    .unwrap()
});
static LABEL_PLACEHOLDER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)[:：]\s*(?:待验收|待填写|待补充|待确认|待结论|待完成|待填|待补|待定|待|tbd|todo|n/a|暂无|—+|–|-+)\s*[。.]?\s*$",
    )
    .unwrap()
});

fn strip_contract_noise(text: &str) -> String {
    // Remove <!-- ... --> (non-greedy, multiline), then blank out the two
    // template-notice line shapes (the matched text, not the newline).
    let mut cleared = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        cleared.push_str(&rest[..start]);
        rest = &rest[start + 4..];
        match rest.find("-->") {
            Some(end) => {
                rest = &rest[end + 3..];
            }
            None => {
                rest = "";
                break;
            }
        }
    }
    cleared.push_str(rest);
    cleared
        .split('\n')
        .map(|line| {
            let t = line.trim_start_matches([' ', '\t']);
            let body = t.strip_prefix('>').unwrap_or(t);
            let body = body.trim_start_matches([' ', '\t']);
            if body.starts_with("S=agent") {
                return String::new();
            }
            // (?:仅\s*)?`?leader`?\s*写
            let mut b = body;
            if let Some(after) = b.strip_prefix('仅') {
                b = after.trim_start();
            }
            if let Some(after) = b.strip_prefix('`') {
                b = after;
            }
            if let Some(after) = b.strip_prefix("leader") {
                let after = after.strip_prefix('`').unwrap_or(after);
                if after.trim_start().starts_with('写') {
                    return String::new();
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn acceptance_section_body(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0usize;
    let mut level: Option<usize> = None;
    while idx < lines.len() {
        let line = lines[idx];
        let hashes = line.chars().take_while(|c| *c == '#').count();
        // /^(#{2,6})[ \t]*[^\n]*验收结论[^\n]*$/ — greedy 2..6 hashes,
        // the rest of the line must contain 验收结论.
        if hashes >= 2 {
            let level_here = usize::min(hashes, 6);
            let rest = &line[level_here..];
            if rest.contains("验收结论") {
                level = Some(level_here);
                idx += 1;
                break;
            }
        }
        idx += 1;
    }
    let level = level?;
    let mut body: Vec<&str> = Vec::new();
    while idx < lines.len() {
        let line = lines[idx];
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes)
            && hashes <= level
            && line[hashes..]
                .chars()
                .next()
                .is_some_and(|c| c == ' ' || c == '\t')
            && !line[hashes..].trim().is_empty()
        {
            break;
        }
        body.push(line);
        idx += 1;
    }
    Some(body.join("\n"))
}

/// JS `isContractClosed(conPath)`.
pub fn is_contract_closed(con_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(con_path) else {
        return false;
    };
    let Some(body) = acceptance_section_body(&strip_contract_noise(&raw)) else {
        return false;
    };
    let mut kept: Vec<String> = Vec::new();
    for line in body
        .split('\n')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !PLACEHOLDER_LINE_RE.is_match(l))
    {
        if LABEL_PLACEHOLDER_RE.is_match(&line) {
            continue;
        }
        let stripped = TRAILING_PLACEHOLDER_RE
            .replace(&line, "")
            .trim()
            .to_string();
        if stripped.is_empty() {
            continue;
        }
        if PLACEHOLDER_LINE_RE.is_match(&stripped) {
            continue;
        }
        if stripped.ends_with(':') || stripped.ends_with('：') {
            continue;
        }
        kept.push(stripped);
    }
    let joined = kept.join("\n");
    let cleaned: String = joined
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '*' | '_'
                    | '`'
                    | '>'
                    | '#'
                    | '|'
                    | '~'
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '「'
                    | '」'
            ) && !c.is_whitespace()
                && !matches!(
                    *c,
                    ':' | '：'
                        | ','
                        | '，'
                        | '。'
                        | '；'
                        | ';'
                        | '、'
                        | '.'
                        | '!'
                        | '！'
                        | '?'
                        | '？'
                        | '='
                        | '+'
                        | '…'
                        | '·'
                        | '-'
                )
        })
        .collect();
    !cleaned.is_empty()
}

const SUPERVISOR_GENERIC_PREFIXES: &[&str] = &[
    "多", "各", "每", "所有", "全部", "多个", "两位", "两个", "若干", "任意", "任一", "众", "双",
];
const SUPERVISOR_GENERIC_SUFFIXES: &[&str] = &[
    "测试", "模式", "并行", "角色", "职位", "个数", "数量", "名单", "列表", "汇总", "总览", "协作",
];

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn mentions_supervisor_seat(text: &str, name: &str, primary: bool) -> bool {
    let lower = text.to_lowercase();
    let lower_name = name.to_lowercase();
    // execution-<name>.md / submission-<name>.md (case-insensitive).
    for prefix in ["execution-", "submission-"] {
        let needle = format!("{prefix}{lower_name}.md");
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(&needle) {
            let after = from + rel + needle.len();
            let ok_after = lower[after..]
                .chars()
                .next()
                .is_none_or(|c| !is_ascii_word_char(c));
            if ok_after {
                return true;
            }
            from += rel + 1;
        }
    }
    if primary {
        for needle in ["execution.md", "submission.md"] {
            let mut from = 0usize;
            while let Some(rel) = lower[from..].find(needle) {
                let start = from + rel;
                let before_ok = start == 0
                    || lower[..start]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !is_ascii_word_char(c));
                let after = start + needle.len();
                let after_ok = lower[after..]
                    .chars()
                    .next()
                    .is_none_or(|c| !is_ascii_word_char(c));
                if before_ok && after_ok {
                    return true;
                }
                from = start + 1;
            }
        }
    }
    // Word-boundary mentions of the seat name itself (lookbehind/lookahead
    // in JS; emulated with ASCII word-char tests).
    let chars: Vec<char> = lower.chars().collect();
    let name_chars: Vec<char> = lower_name.chars().collect();
    if name_chars.is_empty() || name_chars.len() > chars.len() {
        return false;
    }
    let mut i = 0usize;
    while i + name_chars.len() <= chars.len() {
        if chars[i..i + name_chars.len()] == name_chars[..] {
            let before_ok = i == 0 || !is_ascii_word_char(chars[i - 1]);
            let after_idx = i + name_chars.len();
            let after_ok =
                after_idx >= chars.len() || !is_ascii_word_char(chars[after_idx]);
            if before_ok && after_ok {
                if name == "supervisor" {
                    let before: String =
                        chars[i.saturating_sub(8)..i].iter().collect();
                    let after: String = chars
                        [after_idx..usize::min(after_idx + 8, chars.len())]
                        .iter()
                        .collect();
                    let generic_prefix = SUPERVISOR_GENERIC_PREFIXES
                        .iter()
                        .any(|p| before.trim_end().ends_with(*p));
                    let generic_suffix = SUPERVISOR_GENERIC_SUFFIXES
                        .iter()
                        .any(|s| after.trim_start().starts_with(*s));
                    if generic_prefix || generic_suffix {
                        i += 1;
                        continue;
                    }
                }
                return true;
            }
        }
        i += 1;
    }
    false
}

/// JS `isContractAssignedToSupervisor(conPath, role, supervisorNames)`.
pub fn is_contract_assigned_to_supervisor(
    con_path: &Path,
    role: &str,
    supervisor_names: &[String],
) -> bool {
    let names: Vec<String> = supervisor_names
        .iter()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    if names.len() <= 1 {
        return true;
    }
    let Ok(text) = std::fs::read_to_string(con_path) else {
        return true;
    };
    let body = strip_contract_noise(&text);
    let primary = names[0].clone();
    if mentions_supervisor_seat(&body, role, role == primary) {
        return true;
    }
    let other_mentioned = names
        .iter()
        .any(|n| n != role && mentions_supervisor_seat(&body, n, *n == primary));
    !other_mentioned
}

// ---------------------------------------------------------------------------
// Subcli validation (JS lines 829-962)

/// Options for [`validate_subcli_rows`] (JS `opts`: custom `engines` map
/// and runtime `capabilities`).
#[derive(Debug, Clone, Default)]
pub struct ValidateSubcliOptions {
    /// Custom engine specs by id (`opts.engines`); entries without a
    /// `subcli` block fall back to the JS fallback-only sets.
    pub engines: Option<IndexMap<String, EngineSpec>>,
    /// Runtime capabilities JSON (`opts.capabilities`), used only for
    /// effort-tier resolution.
    pub capabilities: Option<Value>,
}

/// One row of a [`ValidateSubcliResult`] (JS `rows[]` entries).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubcliRowValidation {
    /// Row index in the input list.
    pub index: usize,
    /// The row that was validated.
    pub row: SubcliRow,
    /// Whether this row alone is valid.
    pub ok: bool,
    /// This row's error strings.
    pub errors: Vec<String>,
}

/// JS `validateSubcliRows` return value. Note: the JS also accepts a
/// non-array `subclis` (returning the `必须为数组` error); the typed Rust
/// signature makes that case unrepresentable (see [`validate_subcli_rows`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidateSubcliResult {
    /// All rows valid.
    pub ok: bool,
    /// First error (`errors[0]`), absent when `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// All errors flattened in row order.
    pub errors: Vec<String>,
    /// Per-row report.
    pub rows: Vec<SubcliRowValidation>,
}

const FALLBACK_CAN_SPAWN: &[&str] = &["claude", "codex", "agy"];
const FALLBACK_CAN_BE_SUBCLI: &[&str] = &["pi", "omp", "opencode"];

fn fallback_efforts(id: &str) -> Option<Vec<String>> {
    match id {
        "pi" | "omp" => Some(
            ["off", "minimal", "low", "medium", "high", "xhigh"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        ),
        "opencode" => Some(
            ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        ),
        _ => None,
    }
}

/// JS `resolveEngineSubcliCap(engineId, opts)`.
pub fn resolve_engine_subcli_cap(
    engine_id: &str,
    opts: Option<&ValidateSubcliOptions>,
) -> Option<EngineSubcliCap> {
    let id = engine_id.trim();
    if id.is_empty() {
        return None;
    }
    let custom = opts
        .and_then(|o| o.engines.as_ref())
        .and_then(|m| m.get(id));
    if let Some(spec) = custom {
        if let Some(cap) = &spec.subcli {
            return Some(cap.clone());
        }
        // spec present without [engine.subcli] -> fallback-only below.
    } else {
        let defaults = default_engine_specs();
        match defaults.get(id) {
            Some(spec) => {
                if let Some(cap) = &spec.subcli {
                    return Some(cap.clone());
                }
            }
            None => return None,
        }
    }
    Some(EngineSubcliCap {
        can_spawn: FALLBACK_CAN_SPAWN.contains(&id),
        can_be_subcli: FALLBACK_CAN_BE_SUBCLI.contains(&id),
        efforts: fallback_efforts(id),
    })
}

fn json_value_to_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) => "[object Object]".to_string(),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn resolve_allowed_efforts(
    cli: &str,
    model: &str,
    cap: Option<&EngineSubcliCap>,
    capabilities: Option<&Value>,
) -> Option<Vec<String>> {
    if let Some(caps) = capabilities
        && !caps.is_null() {
            let mut agent: Option<&Value> = None;
            if let Some(agents) = caps.get("agents").and_then(Value::as_array) {
                agent = agents.iter().find(|a| {
                    a.get("id").and_then(Value::as_str) == Some(cli)
                        || a.get("engine").and_then(Value::as_str) == Some(cli)
                });
            } else if let Some(entry) = caps.get(cli)
                && entry.is_object() {
                    agent = Some(entry);
                }
            if let Some(agent) = agent {
                if let Some(models) = agent.get("models").and_then(Value::as_array)
                    && let Some(mod_entry) =
                        models.iter().find(|m| m.get("id").and_then(Value::as_str) == Some(model))
                        && let Some(efforts) =
                            mod_entry.get("efforts").and_then(Value::as_array)
                        {
                            return Some(
                                efforts.iter().map(json_value_to_string).collect(),
                            );
                        }
                if let Some(efforts) = agent.get("efforts").and_then(Value::as_array) {
                    return Some(efforts.iter().map(json_value_to_string).collect());
                }
            }
        }
    cap.and_then(|c| c.efforts.clone())
}

/// JS `validateSubcliRows(members, subclis, opts)`. The JS non-array
/// input branch (`subcli 列表必须为数组`) cannot occur with typed rows;
/// [`select_subcli_row_for_spawn`] surfaces the equivalent error there.
pub fn validate_subcli_rows(
    members: &[RosterMember],
    subclis: &[SubcliRow],
    opts: Option<&ValidateSubcliOptions>,
) -> ValidateSubcliResult {
    let mut member_by_name: IndexMap<String, RosterMember> = IndexMap::new();
    for m in members {
        let m_name = member_name(m).trim().to_string();
        if !m_name.is_empty() {
            member_by_name.insert(m_name, m.clone());
        }
    }
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut rows: Vec<SubcliRowValidation> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for (i, row) in subclis.iter().enumerate() {
        let label = format!("subcli[{i}]");
        let mut row_errors: Vec<String> = Vec::new();
        let fields: [(&str, &str); 8] = [
            ("name", &row.name),
            ("parentName", &row.parent_name),
            ("parentTerm", &row.parent_term),
            ("cli", &row.cli),
            ("model", &row.model),
            ("effort", &row.effort),
            ("status", &row.status),
            ("note", &row.note),
        ];
        for (k, v) in fields {
            if v.contains('|') || v.contains('\r') || v.contains('\n') {
                row_errors.push(format!("{label}.{k}: 禁止包含 | 或换行符"));
            }
        }
        let name = row.name.trim().to_string();
        if !is_valid_subcli_name_pattern(&name) {
            row_errors.push(format!(
                "{label}: 名字 \"{name}\" 不符合 ^[a-z][a-z0-9_-]{{0,31}}$"
            ));
        } else if SUBCLI_RESERVED_NAMES.contains(&name.as_str()) {
            row_errors.push(format!("{label}: 名字 \"{name}\" 为保留名"));
        } else if member_by_name.contains_key(&name) {
            row_errors.push(format!("{label}: 名字 \"{name}\" 与成员重名"));
        } else if seen_names.contains(&name) {
            row_errors.push(format!("{label}: 名字 \"{name}\" 在 subcli 表内重复"));
        } else {
            seen_names.insert(name.clone());
        }

        let parent_name = row.parent_name.trim().to_string();
        let parent_opt = member_by_name.get(&parent_name);
        if parent_opt.is_none() || parent_name == "human" {
            row_errors.push(format!("{label}: 父级名字 \"{parent_name}\" 不在成员表中"));
        } else if let Some(parent) = parent_opt {
            let parent_engine = parent.engine.clone().unwrap_or_default();
            let cap = resolve_engine_subcli_cap(&parent_engine, opts);
            if !cap.is_some_and(|c| c.can_spawn) {
                let engine_display = parent
                    .engine
                    .clone()
                    .unwrap_or_else(|| "null".to_string());
                row_errors.push(format!(
                    "{label}: 父级 \"{parent_name}\" 的引擎 \"{engine_display}\" 不允许派发 subcli（canSpawn=false）"
                ));
            }
        }

        let cli = row.cli.trim().to_string();
        let cli_cap = resolve_engine_subcli_cap(&cli, opts);
        if !cli_cap.as_ref().is_some_and(|c| c.can_be_subcli) {
            row_errors.push(format!(
                "{label}: CLI \"{cli}\" 不支持作为 subcli（canBeSubcli=false）"
            ));
        }

        let model = row.model.trim().to_string();
        if model.is_empty()
            || model.chars().any(char::is_whitespace)
            || model.contains('|')
        {
            row_errors.push(format!("{label}: 模型 \"{model}\" 非空且不得含空白或 |"));
        }

        let effort = row.effort.trim().to_string();
        if !effort.is_empty() {
            let caps = opts.and_then(|o| o.capabilities.as_ref());
            if let Some(allowed) =
                resolve_allowed_efforts(&cli, &model, cli_cap.as_ref(), caps)
                && !allowed.iter().any(|a| a == &effort) {
                    let joined = allowed.join(", ");
                    let shown = if joined.is_empty() { "无" } else { &joined };
                    row_errors.push(format!(
                        "{label}: 思考档位 \"{effort}\" 不在 {cli} 允许档位内（{shown}）"
                    ));
                }
        }

        let ok = row_errors.is_empty();
        errors.extend(row_errors.iter().cloned());
        rows.push(SubcliRowValidation {
            index: i,
            row: row.clone(),
            ok,
            errors: row_errors,
        });
    }

    if errors.is_empty() {
        ValidateSubcliResult {
            ok: true,
            error: None,
            errors,
            rows,
        }
    } else {
        ValidateSubcliResult {
            error: Some(errors[0].clone()),
            ok: false,
            errors,
            rows,
        }
    }
}

/// `SUBCLI_NAME_RE` pattern test only (no reserved-name check).
pub fn is_valid_subcli_name_pattern(name: &str) -> bool {
    // SUBCLI_NAME_RE only (reserved names handled by the caller branch).
    if name.is_empty() || name.len() > 32 {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

// ---------------------------------------------------------------------------
// selectSubcliRowForSpawn (scripts/subcli.mjs, I-194)

/// Caller identity for [`select_subcli_row_for_spawn`] (JS `detected`).
#[derive(Debug, Clone, Default)]
pub struct DetectedCaller {
    /// Detected seat name.
    pub name: Option<String>,
    /// Detected role (JS `role`; host human detection uses this).
    pub role: Option<String>,
    /// Whether the caller runs inside an hc terminal.
    pub in_hc: bool,
}

/// Selection options (JS `--parent` / `--subcli`).
#[derive(Debug, Clone, Default)]
pub struct SelectSubcliOptions {
    /// Requested parent member name (`--parent`).
    pub parent: Option<String>,
    /// Requested subcli row name (`--subcli`).
    pub subcli: Option<String>,
}

/// Outcome of [`select_subcli_row_for_spawn`] (JS return object; on
/// success `message` is absent and `exit_code` is `0`).
#[derive(Debug, Clone, PartialEq)]
pub struct SelectSubcliResult {
    /// Selection + selected-row validation passed.
    pub ok: bool,
    /// JS `exitCode` (0 on success).
    pub exit_code: i32,
    /// Failure message (JS `message`).
    pub message: Option<String>,
    /// Selected row (clone of `roster.subclis[selected_index]`).
    pub selected: Option<SubcliRow>,
    /// Index of the selected row.
    pub selected_index: Option<usize>,
    /// Parent member of the selected row.
    pub parent_member: Option<RosterMember>,
    /// Warnings for other invalid rows (never blocks dispatch).
    pub warnings: Vec<String>,
}

impl SelectSubcliResult {
    fn fail(exit_code: i32, message: String) -> Self {
        Self {
            ok: false,
            exit_code,
            message: Some(message),
            selected: None,
            selected_index: None,
            parent_member: None,
            warnings: Vec::new(),
        }
    }
}

/// JS `isHostHuman(detected, roster)` in subcli.mjs.
pub fn is_host_human(detected: &DetectedCaller, roster: &Roster) -> bool {
    !detected.in_hc
        && detected.role.as_deref() == Some("human")
        && roster.mode.as_deref() != Some("S")
}

fn present(v: &Option<String>) -> bool {
    v.as_ref().is_some_and(|s| !s.is_empty())
}

/// JS `selectSubcliRowForSpawn` (scripts/subcli.mjs:431). Only the
/// selected row is validated; other invalid rows become `warnings`.
pub fn select_subcli_row_for_spawn(
    roster: &Roster,
    detected: &DetectedCaller,
    opts: &SelectSubcliOptions,
) -> SelectSubcliResult {
    let subclis = &roster.subclis;
    if subclis.is_empty() {
        return SelectSubcliResult::fail(
            3,
            "当前项目未启用任何 subcli（ledger/roster.md ## subcli 为空）".to_string(),
        );
    }
    let members = &roster.members;
    let host_human = is_host_human(detected, roster);
    let parent_opt = if present(&opts.parent) {
        opts.parent.as_deref()
    } else {
        None
    };
    let subcli_opt = if present(&opts.subcli) {
        opts.subcli.as_deref()
    } else {
        None
    };

    if parent_opt.is_some() && !host_human {
        return SelectSubcliResult::fail(
            2,
            "越权：仅宿主机 human（协作席位）可使用 --parent 参数".to_string(),
        );
    }

    let selected_idx: Option<usize>;
    if host_human {
        if let Some(parent) = parent_opt {
            let parent_member = members
                .iter()
                .find(|m| m.name == parent && m.name != "human");
            if parent_member.is_none() {
                return SelectSubcliResult::fail(
                    3,
                    format!("roster 无此父级成员 \"{parent}\""),
                );
            }
            let rows: Vec<usize> = subclis
                .iter()
                .enumerate()
                .filter(|(_, r)| r.parent_name == parent)
                .map(|(i, _)| i)
                .collect();
            if rows.is_empty() {
                return SelectSubcliResult::fail(
                    3,
                    format!("成员 \"{parent}\" 未启用 subcli"),
                );
            }
            if let Some(want) = subcli_opt {
                match rows.iter().find(|&&i| subclis[i].name == want) {
                    Some(&i) => selected_idx = Some(i),
                    None => {
                        if let Some(other) =
                            subclis.iter().find(|r| r.name == want)
                        {
                            return SelectSubcliResult::fail(
                                2,
                                format!(
                                    "越权/不匹配：subcli \"{want}\" 归属 {}，而非 {parent}",
                                    other.parent_name
                                ),
                            );
                        }
                        return SelectSubcliResult::fail(
                            3,
                            format!("未找到 subcli \"{want}\""),
                        );
                    }
                }
            } else if rows.len() == 1 {
                selected_idx = Some(rows[0]);
            } else {
                let labels: Vec<String> =
                    rows.iter().map(|&i| subclis[i].name.clone()).collect();
                return SelectSubcliResult::fail(
                    2,
                    format!(
                        "成员 \"{parent}\" 启用了多个 subcli（{}），请指定 --subcli",
                        labels.join(", ")
                    ),
                );
            }
        } else if let Some(want) = subcli_opt {
            match subclis.iter().position(|r| r.name == want) {
                Some(i) => selected_idx = Some(i),
                None => {
                    return SelectSubcliResult::fail(
                        3,
                        format!("未找到 subcli \"{want}\""),
                    );
                }
            }
        } else if subclis.len() == 1 {
            selected_idx = Some(0);
        } else {
            let labels: Vec<String> = subclis.iter().map(|r| r.name.clone()).collect();
            return SelectSubcliResult::fail(
                2,
                format!(
                    "宿主机派活请指定 --parent 或 --subcli（可选：{}）",
                    labels.join(", ")
                ),
            );
        }
    } else {
        let caller_name = match detected
            .name
            .as_ref()
            .filter(|s| !s.is_empty())
            .or_else(|| detected.role.as_ref().filter(|s| !s.is_empty()))
        {
            Some(s) => s.clone(),
            None => String::new(),
        };
        let rows: Vec<usize> = subclis
            .iter()
            .enumerate()
            .filter(|(_, r)| r.parent_name == caller_name)
            .map(|(i, _)| i)
            .collect();
        if rows.is_empty() {
            return SelectSubcliResult::fail(
                3,
                format!("席位 \"{caller_name}\" 未启用 subcli"),
            );
        }
        if let Some(want) = subcli_opt {
            match rows.iter().find(|&&i| subclis[i].name == want) {
                Some(&i) => selected_idx = Some(i),
                None => {
                    if let Some(other) = subclis.iter().find(|r| r.name == want) {
                        return SelectSubcliResult::fail(
                            2,
                            format!(
                                "越权：subcli \"{want}\" 归属 {}，当前调用者为 {caller_name}",
                                other.parent_name
                            ),
                        );
                    }
                    return SelectSubcliResult::fail(
                        3,
                        format!("未找到 subcli \"{want}\""),
                    );
                }
            }
        } else if rows.len() == 1 {
            selected_idx = Some(rows[0]);
        } else {
            let labels: Vec<String> =
                rows.iter().map(|&i| subclis[i].name.clone()).collect();
            return SelectSubcliResult::fail(
                2,
                format!(
                    "席位 \"{caller_name}\" 启用了多个 subcli（{}），请指定 --subcli",
                    labels.join(" / "),
                ),
            );
        }
    }

    let selected_index = selected_idx.unwrap_or(0);
    let selected = subclis[selected_index].clone();
    let validation = validate_subcli_rows(members, subclis, None);
    let selected_errors: Vec<String> = validation
        .rows
        .iter()
        .find(|r| r.index == selected_index)
        .map(|r| r.errors.clone())
        .unwrap_or_default();

    let mut warnings: Vec<String> = Vec::new();
    for entry in &validation.rows {
        if entry.index == selected_index || entry.ok {
            continue;
        }
        warnings.push(format!(
            "subcli[{}] {}（父级 {}）不合法，已跳过：{}",
            entry.index,
            entry.row.name,
            entry.row.parent_name,
            entry.errors.join("；")
        ));
    }

    if !selected_errors.is_empty() {
        return SelectSubcliResult {
            ok: false,
            exit_code: 3,
            message: Some(format!(
                "subcli \"{}\" 配置不合法（subcli[{}]）：{}",
                selected.name,
                selected_index,
                selected_errors.join("；")
            )),
            selected: None,
            selected_index: None,
            parent_member: None,
            warnings,
        };
    }

    let status_trim = selected.status.trim().to_string();
    if status_trim == "⏸" || status_trim == "disabled" || status_trim == "off" {
        return SelectSubcliResult {
            ok: false,
            exit_code: 3,
            message: Some(format!(
                "subcli \"{}\" 当前已暂停（状态 {status_trim}）",
                selected.name
            )),
            selected: None,
            selected_index: None,
            parent_member: None,
            warnings,
        };
    }

    let parent_member = members
        .iter()
        .find(|m| member_name(m) == selected.parent_name)
        .cloned();

    SelectSubcliResult {
        ok: true,
        exit_code: 0,
        message: None,
        selected: Some(selected),
        selected_index: Some(selected_index),
        parent_member,
        warnings,
    }
}

// ---------------------------------------------------------------------------
// updateRosterMember (JS lines 964-1106)

/// Field patch for [`update_roster_member`] (JS `patch` object; `None`
/// fields are skipped, `Some("")` writes an empty cell like JS `null`).
#[derive(Debug, Clone, Default)]
pub struct RosterMemberPatch {
    /// engine.
    pub engine: Option<String>,
    /// hcTerm.
    pub hc_term: Option<String>,
    /// nativeId.
    pub native_id: Option<String>,
    /// home.
    pub home: Option<String>,
    /// space.
    pub space: Option<String>,
    /// status.
    pub status: Option<String>,
    /// note.
    pub note: Option<String>,
    /// Optional CAS precondition on current `hcTerm` (`Some(None)` = empty/`—`/`-`).
    pub expected_hc_term: Option<Option<String>>,
}

/// Error prefix emitted when an `expected_hc_term` CAS precondition fails.
pub const ROSTER_CAS_CONFLICT_PREFIX: &str = "CAS 冲突";

/// JS `updateRosterMember` return value.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateRosterMemberResult {
    /// Whether the write succeeded.
    pub ok: bool,
    /// Whether the member row matched.
    pub matched: bool,
    /// `## subcli` rows whose parent terminal was synced.
    pub updated_subcli_rows: usize,
    /// Error message when `ok` is false.
    pub error: Option<String>,
}

pub(crate) fn engine_safe(v: &str) -> bool {
    // /^[A-Za-z][A-Za-z0-9._-]*$/
    let mut chars = v.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub(crate) fn native_id_safe(v: &str) -> bool {
    // /^[A-Za-z0-9._][A-Za-z0-9._-]*$/ (reject leading '-')
    !v.is_empty() && !v.starts_with('-')
        && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub(crate) fn atomic_tmp_path(dir: &Path, base: &str) -> PathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    dir.join(format!(".{base}.tmp-{}-{millis}", std::process::id()))
}

/// Thin shell delegating to [`update_roster_member_with_env`] over the
/// process environment. JS `updateRosterMember(root, name, patch, onLog)`. The test-guard
/// assert runs before the try block in JS (throws); here it surfaces as
/// `Err`. All other failures return `ok: false` with `error`, like JS.
pub fn update_roster_member<F: Fn(&str, &str)>(
    root: &Path,
    name: &str,
    patch: &RosterMemberPatch,
    on_log: F,
) -> anyhow::Result<UpdateRosterMemberResult> {
    update_roster_member_with_env(root, name, patch, on_log, &crate::test_guard::process_env())
}

/// Explicit-env core for [`update_roster_member`]: the test-guard assert
/// runs against `env` only (see [`assert_writable_root_with_env`]).
pub fn update_roster_member_with_env<F: Fn(&str, &str)>(
    root: &Path,
    name: &str,
    patch: &RosterMemberPatch,
    on_log: F,
    env: &HashMap<String, String>,
) -> anyhow::Result<UpdateRosterMemberResult> {
    assert_writable_root_with_env(root, "roster.update", env)
        .map_err(anyhow::Error::msg)?;
    let fail = |error: String| UpdateRosterMemberResult {
        ok: false,
        matched: false,
        updated_subcli_rows: 0,
        error: Some(error),
    };
    let target_name = name.trim().to_string();
    if target_name.is_empty() || target_name == "human" {
        return Ok(fail(format!("非法成员名: {name}")));
    }
    // Clean patch in JS field order.
    let mut clean: Vec<(&'static str, String)> = Vec::new();
    let fields: [(&str, &Option<String>); 7] = [
        ("engine", &patch.engine),
        ("hcTerm", &patch.hc_term),
        ("nativeId", &patch.native_id),
        ("home", &patch.home),
        ("space", &patch.space),
        ("status", &patch.status),
        ("note", &patch.note),
    ];
    for (field, value) in fields {
        let Some(val) = value else {
            continue;
        };
        let val = val.clone();
        if val.contains('|') || val.contains('\r') || val.contains('\n') {
            let msg = format!("字段 {field} 禁止包含 | 或换行符（防列注入）");
            on_log(&format!("{target_name} roster 回写失败"), &msg);
            return Ok(fail(msg));
        }
        if field == "engine" && !engine_safe(&val) {
            let msg = format!("非法引擎（防列注入）：engine={val}");
            on_log(&format!("{target_name} roster 回写失败"), &msg);
            return Ok(fail(msg));
        }
        if field == "nativeId" && val != "?" && !native_id_safe(&val) {
            let short: String = val.chars().take(12).collect();
            let msg = format!("非法会话 id（防列注入）：id={short}");
            on_log(&format!("{target_name} roster 回写失败"), &msg);
            return Ok(fail(msg));
        }
        clean.push((match field {
            "engine" => "engine",
            "hcTerm" => "hcTerm",
            "nativeId" => "nativeId",
            "home" => "home",
            "space" => "space",
            "status" => "status",
            _ => "note",
        }, val));
    }

    let inner = |on_log: &F| -> Result<UpdateRosterMemberResult, String> {
        let rp = root.join("ledger").join("roster.md");
        let rs = std::fs::read_to_string(&rp).map_err(|e| e.to_string())?;
        let eol = if rs.contains("\r\n") { "\r\n" } else { "\n" };
        let (raw_lines, effective_lines) = strip_html_comments_by_line(&rs);
        let has_members_heading = effective_lines
            .iter()
            .any(|l| is_h2_with_prefix(l.trim(), "成员"));

        let hc_term_patch: Option<String> = clean
            .iter()
            .find(|(k, _)| *k == "hcTerm")
            .map(|(_, v)| v.clone());

        let mut section = SectionKind::Other;
        let mut at_top = true;
        let mut member_col: Option<MemberColMap> = None;
        let mut subcli_col: Option<SubcliColMap> = None;
        let mut matched = false;
        let mut updated_subcli_rows = 0usize;
        let mut out_lines: Vec<String> = Vec::with_capacity(raw_lines.len());

        for (idx, line) in raw_lines.iter().enumerate() {
            let eff = &effective_lines[idx];
            let trimmed = eff.trim();
            if trimmed.is_empty() {
                out_lines.push(line.clone());
                continue;
            }
            if let Some(heading) = h2_heading_text(trimmed) {
                section = detect_heading_section(&heading);
                at_top = false;
                if section == SectionKind::Members {
                    member_col = None;
                }
                if section == SectionKind::Subcli {
                    subcli_col = None;
                }
                out_lines.push(line.clone());
                continue;
            }
            if section == SectionKind::Subcli {
                let Some(hc) = &hc_term_patch else {
                    out_lines.push(line.clone());
                    continue;
                };
                if !trimmed.starts_with('|') {
                    out_lines.push(line.clone());
                    continue;
                }
                let cells = split_pipe_cells(trimmed);
                if is_separator_row(&cells) {
                    out_lines.push(line.clone());
                    continue;
                }
                if subcli_col.is_none() {
                    if cells.iter().any(|c| c == "名字" || c == "父级名字") {
                        subcli_col = Some(build_subcli_col_map(&cells));
                    }
                    out_lines.push(line.clone());
                    continue;
                }
                let col = subcli_col.unwrap();
                let (Some(pn), Some(pt)) = (col.parent_name, col.parent_term) else {
                    out_lines.push(line.clone());
                    continue;
                };
                if cell_at(&cells, pn) != target_name {
                    out_lines.push(line.clone());
                    continue;
                }
                let mut parts: Vec<String> = line.split('|').map(|s| s.to_string()).collect();
                let part_idx = 1 + pt;
                if part_idx + 1 < parts.len() {
                    parts[part_idx] = format!(" {hc} ");
                    updated_subcli_rows += 1;
                    out_lines.push(parts.join("|"));
                } else {
                    out_lines.push(line.clone());
                }
                continue;
            }
            let allow = if has_members_heading {
                section == SectionKind::Members
            } else {
                at_top || section == SectionKind::Mode
            };
            if !allow || !trimmed.starts_with('|') {
                out_lines.push(line.clone());
                continue;
            }
            let cells = split_pipe_cells(trimmed);
            if is_separator_row(&cells) {
                out_lines.push(line.clone());
                continue;
            }
            if member_col.is_none() {
                if cell_at(&cells, 0) == "名字"
                    || cell_at(&cells, 0) == "职位"
                    || (cells.iter().any(|c| c == "名字")
                        && cells.iter().any(|c| c == "引擎"))
                    || (cells.iter().any(|c| c == "职位")
                        && cells.iter().any(|c| c == "引擎"))
                {
                    member_col = Some(build_member_col_map(&cells));
                }
                out_lines.push(line.clone());
                continue;
            }
            if matched {
                out_lines.push(line.clone());
                continue;
            }
            let col = member_col.unwrap();
            let key_idx = col.name.or(col.position);
            let Some(key_idx) = key_idx else {
                out_lines.push(line.clone());
                continue;
            };
            if cell_at(&cells, key_idx) != target_name {
                out_lines.push(line.clone());
                continue;
            }
            if let Some(exp) = &patch.expected_hc_term {
                let norm = |v: &str| { let t = v.trim(); (!t.is_empty() && !matches!(t, "—" | "-")).then(|| t.to_string()) };
                let (cur, exp_n) = (col.hc_term.map(|i| cell_at(&cells, i)).and_then(norm), exp.as_deref().and_then(norm));
                if cur != exp_n {
                    let msg = format!("{ROSTER_CAS_CONFLICT_PREFIX}: hcTerm 期望 {exp_n:?} 实际 {cur:?}");
                    on_log(&format!("{target_name} roster CAS 冲突"), &msg);
                    return Ok(UpdateRosterMemberResult { ok: false, matched: true, updated_subcli_rows: 0, error: Some(msg) });
                }
            }
            let mut parts: Vec<String> = line.split('|').map(|s| s.to_string()).collect();
            let mut touched = false;
            for (field, val) in &clean {
                let col_idx = match *field {
                    "engine" => col.engine,
                    "hcTerm" => col.hc_term,
                    "nativeId" => col.native_id,
                    "home" => col.home,
                    "space" => col.space,
                    "status" => col.status,
                    "note" => col.note,
                    _ => None,
                };
                let Some(col_idx) = col_idx else {
                    continue;
                };
                let part_idx = 1 + col_idx;
                if part_idx + 1 < parts.len() {
                    parts[part_idx] = format!(" {val} ");
                    touched = true;
                }
            }
            if !touched {
                out_lines.push(line.clone());
                continue;
            }
            matched = true;
            out_lines.push(parts.join("|"));
        }

        if !matched {
            let msg = format!("未找到非注释 {target_name} 行");
            on_log(&format!("{target_name} roster 回写未命中"), &msg);
            return Ok(UpdateRosterMemberResult {
                ok: false,
                matched: false,
                updated_subcli_rows: 0,
                error: Some(msg),
            });
        }
        let tmp = atomic_tmp_path(
            rp.parent().unwrap_or(root),
            "roster.md",
        );
        std::fs::write(&tmp, out_lines.join(eol)).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &rp).map_err(|e| e.to_string())?;
        let summary: Vec<String> = clean.iter().map(|(k, v)| format!("{k} → {v}")).collect();
        on_log(
            &format!("{target_name} roster 回写"),
            &summary.join("、"),
        );
        Ok(UpdateRosterMemberResult {
            ok: true,
            matched: true,
            updated_subcli_rows,
            error: None,
        })
    };

    match inner(&on_log) {
        Ok(r) => Ok(r),
        Err(e) => {
            on_log(&format!("{name} roster 回写失败"), &e);
            Ok(UpdateRosterMemberResult {
                ok: false,
                matched: false,
                updated_subcli_rows: 0,
                error: Some(e),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Seat-env section rendering + upsert (JS lines 1108-1246)

fn seat_env_cell(raw: &str) -> String {
    let Some(s) = empty_placeholder_to_null(raw) else {
        return "—".to_string();
    };
    // /[|\r\n]+/g -> ' ', then trim, empty -> fallback '—'
    let mut out = String::new();
    let mut in_run = false;
    for c in s.chars() {
        if c == '|' || c == '\r' || c == '\n' {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(c);
        }
    }
    let t = out.trim();
    if t.is_empty() {
        "—".to_string()
    } else {
        t.to_string()
    }
}

/// Options for [`render_seat_env_section`].
#[derive(Debug, Clone)]
pub struct SeatEnvRenderOptions {
    /// Home dir for `~` compression (default `$HOME`).
    pub home_dir: Option<PathBuf>,
    /// Line ending (default `\n`).
    pub eol: String,
}

impl Default for SeatEnvRenderOptions {
    fn default() -> Self {
        Self {
            home_dir: None,
            eol: "\n".to_string(),
        }
    }
}

/// Thin shell delegating to [`render_seat_env_section_with_env`] over the
/// process environment: JS `renderSeatEnvSection(seatEnvs, opts)`.
pub fn render_seat_env_section(seat_envs: &[SeatEnv], opts: &SeatEnvRenderOptions) -> String {
    render_seat_env_section_with_env(seat_envs, opts, &crate::test_guard::process_env())
}

/// Explicit-env core for [`render_seat_env_section`]: `~` compression home
/// is `opts.home_dir` when set/non-empty, else `$HOME` from `env`.
pub fn render_seat_env_section_with_env(
    seat_envs: &[SeatEnv],
    opts: &SeatEnvRenderOptions,
    env: &HashMap<String, String>,
) -> String {
    let list: Vec<&SeatEnv> = seat_envs
        .iter()
        .filter(|s| empty_placeholder_to_null(&s.name).is_some())
        .collect();
    if list.is_empty() {
        return String::new();
    }
    let home_dir = opts
        .home_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| homedir_with_env(env));
    let eol = &opts.eol;
    let mut lines: Vec<String> = vec![
        SEAT_ENV_HEADING.to_string(),
        String::new(),
        SEAT_ENV_TABLE_HEADER.to_string(),
        SEAT_ENV_TABLE_SEP.to_string(),
    ];
    for s in list {
        lines.push(format!(
            "| {} | {} | {} | {} | {} |",
            seat_env_cell(&s.name),
            seat_env_cell(&s.engine),
            seat_env_cell(&s.native_id),
            seat_env_cell(&format_seat_env_path(
                s.account_home.as_deref().unwrap_or(""),
                &home_dir
            )),
            seat_env_cell(&format_seat_env_path(
                s.instance_dir.as_deref().unwrap_or(""),
                &home_dir
            )),
        ));
    }
    format!("{}{eol}", lines.join(eol))
}

fn strip_trailing_eol(s: &str) -> &str {
    // /\r?\n$/ — one trailing CRLF or LF.
    if let Some(x) = s.strip_suffix("\r\n") {
        x
    } else if let Some(x) = s.strip_suffix('\n') {
        x
    } else {
        s
    }
}

fn replace_seat_env_section(text: &str, rendered: &str, eol: &str) -> String {
    let (raw_lines, effective_lines) = strip_html_comments_by_line(text);
    let is_heading = |i: usize| is_h2_with_prefix(effective_lines[i].trim(), "席位环境");
    let is_any_h2 = |i: usize| {
        let t = effective_lines[i].trim();
        t.starts_with("##")
            && t[2..].chars().next().is_some_and(char::is_whitespace)
    };
    let start = (0..raw_lines.len()).find(|&i| is_heading(i));
    let mut out: Vec<String>;
    match start {
        Some(start) => {
            let mut end = start + 1;
            while end < raw_lines.len() && !is_any_h2(end) {
                end += 1;
            }
            let mut before: Vec<String> = raw_lines[..start].to_vec();
            let mut after: Vec<String> = raw_lines[end..].to_vec();
            while before.last().is_some_and(|l| l.trim().is_empty()) {
                before.pop();
            }
            while after.first().is_some_and(|l| l.trim().is_empty()) {
                after.remove(0);
            }
            let block: Vec<String> = if rendered.is_empty() {
                Vec::new()
            } else {
                split_lines_js(strip_trailing_eol(rendered))
                    .into_iter()
                    .collect()
            };
            out = before;
            if !block.is_empty() {
                if !out.is_empty() {
                    out.push(String::new());
                }
                out.extend(block);
            }
            if !after.is_empty() {
                if !out.is_empty() {
                    out.push(String::new());
                }
                out.extend(after);
            }
        }
        None => {
            if rendered.is_empty() {
                return text.to_string();
            }
            out = raw_lines.clone();
            while out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
            if !out.is_empty() {
                out.push(String::new());
            }
            out.extend(split_lines_js(strip_trailing_eol(rendered)));
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("{}{eol}", out.join(eol))
    }
}

/// JS `upsertRosterSeatEnv` result.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertSeatEnvResult {
    /// Whether the call succeeded.
    pub ok: bool,
    /// Whether the file content changed.
    pub changed: bool,
    /// Row count of the section after the write.
    pub count: usize,
    /// Error message when `ok` is false.
    pub error: Option<String>,
}

/// Options for [`upsert_roster_seat_env`].
#[derive(Debug, Clone, Default)]
pub struct UpsertSeatEnvOptions {
    /// Home dir for `~` handling (default `$HOME`).
    pub home_dir: Option<PathBuf>,
}

/// Thin shell delegating to [`upsert_roster_seat_env_with_env`] over the
/// process environment: JS `upsertRosterSeatEnv(root, entries, opts)`.
pub fn upsert_roster_seat_env(
    root: &Path,
    entries: &[SeatEnv],
    opts: &UpsertSeatEnvOptions,
) -> anyhow::Result<UpsertSeatEnvResult> {
    upsert_roster_seat_env_with_env(root, entries, opts, &crate::test_guard::process_env())
}

/// Explicit-env core for [`upsert_roster_seat_env`]: the test-guard assert
/// throws in JS before the try block; here it is `Err` against `env` only,
/// and home/`~` resolution follows `env` when `opts.home_dir` is unset.
pub fn upsert_roster_seat_env_with_env(
    root: &Path,
    entries: &[SeatEnv],
    opts: &UpsertSeatEnvOptions,
    env: &HashMap<String, String>,
) -> anyhow::Result<UpsertSeatEnvResult> {
    assert_writable_root_with_env(root, "upsertRosterSeatEnv", env)
        .map_err(anyhow::Error::msg)?;
    let fail = |error: String| UpsertSeatEnvResult {
        ok: false,
        changed: false,
        count: 0,
        error: Some(error),
    };
    let home_dir = opts
        .home_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| homedir_with_env(env));
    let rp = root.join("ledger").join("roster.md");
    let before = match std::fs::read_to_string(&rp) {
        Ok(v) => v,
        Err(e) => return Ok(fail(e.to_string())),
    };
    let eol = if before.contains("\r\n") { "\r\n" } else { "\n" };
    let (after, count) = merge_seat_env_in_memory(&before, entries, &home_dir, eol, env);
    if after == before { return Ok(UpsertSeatEnvResult { ok: true, changed: false, count, error: None }); }
    let tmp = atomic_tmp_path(rp.parent().unwrap_or(root), "roster.md");
    if let Err(e) = std::fs::write(&tmp, &after).and_then(|_| std::fs::rename(&tmp, &rp)) {
        let _ = std::fs::remove_file(&tmp);
        return Ok(fail(e.to_string()));
    }
    Ok(UpsertSeatEnvResult { ok: true, changed: true, count, error: None })
}

pub(crate) fn merge_seat_env_in_memory(
    before: &str, entries: &[SeatEnv], home_dir: &Path, eol: &str, env: &HashMap<String, String>,
) -> (String, usize) {
    let parse_opts = ParseRosterOptions {
        include_human: true,
        require_engine: false,
        default_mode: Some("S".to_string()),
        strip_parens: false,
        include_role_defs: false,
        home_dir: Some(home_dir.to_path_buf()),
        known_engines: None,
    };
    let parsed = parse_roster_content_with_env(before, &parse_opts, env);

    let mut active: IndexMap<String, RosterMember> = IndexMap::new();
    for m in &parsed.members {
        let Some(n) = empty_placeholder_to_null(&m.name) else {
            continue;
        };
        if n == "human" || active.contains_key(&n) {
            continue;
        }
        active.insert(n, m.clone());
    }
    let mut existing: IndexMap<String, SeatEnv> = IndexMap::new();
    for s in &parsed.seat_envs {
        let Some(n) = empty_placeholder_to_null(&s.name) else {
            continue;
        };
        if !active.contains_key(&n) || existing.contains_key(&n) {
            continue;
        }
        existing.insert(
            n.clone(),
            SeatEnv {
                name: n,
                engine: empty_placeholder_to_null(&s.engine)
                    .unwrap_or_else(|| "—".to_string()),
                native_id: empty_placeholder_to_null(&s.native_id)
                    .unwrap_or_else(|| "—".to_string()),
                account_home: s.account_home.clone().and_then(|v| empty_placeholder_to_null(&v)),
                instance_dir: s.instance_dir.clone().and_then(|v| empty_placeholder_to_null(&v)),
            },
        );
    }
    let mut incoming: IndexMap<String, SeatEnv> = IndexMap::new();
    for e in entries {
        let Some(n) = empty_placeholder_to_null(&e.name) else {
            continue;
        };
        if !active.contains_key(&n) {
            continue;
        }
        incoming.insert(n, e.clone());
    }

    let mut next: Vec<SeatEnv> = Vec::new();
    for (name, member) in &active {
        let prev = existing.get(name).cloned();
        if !incoming.contains_key(name) {
            if let Some(p) = prev {
                next.push(p);
            }
            continue;
        }
        let e = incoming.get(name).cloned().unwrap_or_default();
        let account_home =
            expand_tilde(e.account_home.as_deref().unwrap_or(""), home_dir);
        let instance_dir =
            expand_tilde(e.instance_dir.as_deref().unwrap_or(""), home_dir);
        if account_home.is_none() && instance_dir.is_none() {
            continue;
        }
        next.push(SeatEnv {
            name: name.clone(),
            engine: empty_placeholder_to_null(&e.engine)
                .or_else(|| {
                    empty_placeholder_to_null(member.engine.as_deref().unwrap_or(""))
                })
                .unwrap_or_else(|| "—".to_string()),
            native_id: empty_placeholder_to_null(&e.native_id)
                .or_else(|| {
                    empty_placeholder_to_null(member.native_id.as_deref().unwrap_or(""))
                })
                .unwrap_or_else(|| "—".to_string()),
            account_home,
            instance_dir,
        });
    }

    let rendered = render_seat_env_section_with_env(
        &next,
        &SeatEnvRenderOptions { home_dir: Some(home_dir.to_path_buf()), eol: eol.to_string() },
        env,
    );
    (replace_seat_env_section(before, &rendered, eol), next.len())
}

// ---------------------------------------------------------------------------
// v3.5 upgrade (JS lines 1248-1335 + CLI 1337-1414)

fn insert_after_pipe(line: &str, insertion: &str) -> String {
    // line.replace(/^(\s*)\|/, '$1| ... |') on the raw line.
    let mut idx = 0usize;
    for c in line.chars() {
        if c.is_whitespace() && c != '\n' {
            idx += c.len_utf8();
        } else {
            break;
        }
    }
    if line[idx..].starts_with('|') {
        let mut s = String::with_capacity(line.len() + insertion.len());
        s.push_str(&line[..=idx]);
        s.push_str(insertion);
        s.push_str(&line[idx + 1..]);
        s
    } else {
        line.to_string()
    }
}

#[derive(PartialEq, Clone, Copy)]
enum UpgradeTableMode {
    AlreadyV35,
    InsertName,
}

/// JS `upgradeRosterText(text)`.
pub fn upgrade_roster_text(text: &str) -> String {
    let src = text;
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let (raw_lines, effective_lines) = strip_html_comments_by_line(src);
    let has_members_heading = effective_lines
        .iter()
        .any(|l| is_h2_with_prefix(l.trim(), "成员"));
    let has_subcli_heading = effective_lines
        .iter()
        .any(|l| is_h2_with_prefix(l.trim(), "subcli"));

    let mut section = SectionKind::Other;
    let mut at_top = true;
    let mut table_mode: Option<UpgradeTableMode> = None;
    let mut member_changed = false;
    let mut out_lines: Vec<String> = Vec::with_capacity(raw_lines.len());

    for (idx, line) in raw_lines.iter().enumerate() {
        let eff = &effective_lines[idx];
        let trimmed = eff.trim();
        if trimmed.is_empty() {
            out_lines.push(line.clone());
            continue;
        }
        if let Some(heading) = h2_heading_text(trimmed) {
            section = detect_heading_section(&heading);
            at_top = false;
            if section == SectionKind::Members {
                table_mode = None;
            }
            out_lines.push(line.clone());
            continue;
        }
        let allow = if has_members_heading {
            section == SectionKind::Members
        } else {
            at_top || section == SectionKind::Mode
        };
        if !allow || !trimmed.starts_with('|') {
            out_lines.push(line.clone());
            continue;
        }
        let cells = split_pipe_cells(trimmed);
        match table_mode {
            None => {
                if cells.iter().any(|c| c == "名字") {
                    table_mode = Some(UpgradeTableMode::AlreadyV35);
                    out_lines.push(line.clone());
                } else if cell_at(&cells, 0) == "职位"
                    || (cells.iter().any(|c| c == "职位")
                        && cells.iter().any(|c| c == "引擎"))
                {
                    table_mode = Some(UpgradeTableMode::InsertName);
                    member_changed = true;
                    out_lines.push(insert_after_pipe(line, " 名字 |"));
                } else {
                    out_lines.push(line.clone());
                }
            }
            Some(UpgradeTableMode::AlreadyV35) => {
                out_lines.push(line.clone());
            }
            Some(UpgradeTableMode::InsertName) => {
                if is_separator_row(&cells) {
                    member_changed = true;
                    out_lines.push(insert_after_pipe(line, "---|"));
                } else {
                    let pos_val = cell_at(&cells, 0);
                    if pos_val.is_empty() {
                        out_lines.push(line.clone());
                        continue;
                    }
                    let name_val = if pos_val == "human" {
                        "human"
                    } else {
                        pos_val
                    };
                    member_changed = true;
                    out_lines.push(insert_after_pipe(line, &format!(" {name_val} |")));
                }
            }
        }
    }

    if !member_changed && has_subcli_heading {
        return src.to_string();
    }
    let mut body = out_lines.join(eol);
    if !has_subcli_heading {
        let subcli_block = [
            "## subcli",
            "",
            "max_running: 4",
            "timeout_minutes: 60",
            "stall_minutes: 10",
            "max_attempts: 3",
            "max_write: 3",
            "gc_days: 3",
            "worktree_seed:",
            "",
            SUBCLI_TABLE_HEADER,
            SUBCLI_TABLE_SEP,
            "",
        ]
        .join(eol);
        // JS: body.replace(/(?:\r?\n)+$/, '') — strip trailing CRLF/LF runs.
        let mut trimmed_body: &str = &body;
        loop {
            if let Some(t) = trimmed_body.strip_suffix("\r\n") {
                trimmed_body = t;
            } else if let Some(t) = trimmed_body.strip_suffix('\n') {
                trimmed_body = t;
            } else {
                break;
            }
        }
        body = if trimmed_body.is_empty() {
            subcli_block
        } else {
            format!("{trimmed_body}{eol}{eol}{subcli_block}")
        };
    }
    body
}

fn next_archive_backup_path(archive_dir: &Path, date_str: &str) -> PathBuf {
    let base = format!("{date_str}-roster-before-v3.5");
    let first = archive_dir.join(format!("{base}.md"));
    if !first.exists() {
        return first;
    }
    let mut seq = 2usize;
    loop {
        let cand = archive_dir.join(format!("{base}-{seq}.md"));
        if !cand.exists() {
            return cand;
        }
        seq += 1;
    }
}

/// Result of [`upgrade_roster`] (JS roster.mjs CLI `upgrade`).
#[derive(Debug, Clone, PartialEq)]
pub struct UpgradeRosterResult {
    /// Whether the roster needed upgrading.
    pub changed: bool,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// Backup file written before the upgrade (not written on dry-run).
    pub backup_path: Option<PathBuf>,
    /// Diff lines for dry runs (`- old` / `+ new` pairs, JS CLI format).
    pub diff_lines: Vec<String>,
}

/// Thin shell delegating to [`upgrade_roster_with_env`] over the process
/// environment. File form of the JS CLI `upgrade`: back up the pre-upgrade roster to
/// `ledger/archive/<date>-roster-before-v3.5[-N].md`, then atomically
/// replace `ledger/roster.md`. `root` is the project root (callers use
/// [`find_project_root`] first, like the JS CLI).
pub fn upgrade_roster(root: &Path, dry_run: bool) -> anyhow::Result<UpgradeRosterResult> {
    upgrade_roster_with_env(root, dry_run, &crate::test_guard::process_env())
}

/// Explicit-env core for [`upgrade_roster`]: the test-guard assert runs
/// against `env` only (see [`assert_writable_root_with_env`]).
pub fn upgrade_roster_with_env(
    root: &Path,
    dry_run: bool,
    env: &HashMap<String, String>,
) -> anyhow::Result<UpgradeRosterResult> {
    assert_writable_root_with_env(root, "roster.upgrade", env)
        .map_err(anyhow::Error::msg)?;
    let rp = root.join("ledger").join("roster.md");
    if !rp.exists() {
        anyhow::bail!("未找到项目根（ledger/roster.md）——请传 --project-root <dir>");
    }
    let before = std::fs::read_to_string(&rp)?;
    let after = upgrade_roster_text(&before);
    if before == after {
        return Ok(UpgradeRosterResult {
            changed: false,
            dry_run,
            backup_path: None,
            diff_lines: Vec::new(),
        });
    }
    if dry_run {
        let b_lines = split_lines_js(&before);
        let a_lines = split_lines_js(&after);
        let mut diff = Vec::new();
        for i in 0..usize::max(b_lines.len(), a_lines.len()) {
            let b = b_lines.get(i);
            let a = a_lines.get(i);
            if b != a {
                if let Some(b) = b {
                    diff.push(format!("- {b}"));
                }
                if let Some(a) = a {
                    diff.push(format!("+ {a}"));
                }
            }
        }
        return Ok(UpgradeRosterResult {
            changed: true,
            dry_run: true,
            backup_path: None,
            diff_lines: diff,
        });
    }
    let archive_dir = root.join("ledger").join("archive");
    std::fs::create_dir_all(&archive_dir)?;
    let date_str = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let backup_path = next_archive_backup_path(&archive_dir, &date_str);
    std::fs::write(&backup_path, &before)?;
    let tmp = atomic_tmp_path(rp.parent().unwrap_or(root), "roster.md");
    std::fs::write(&tmp, &after)?;
    std::fs::rename(&tmp, &rp)?;
    Ok(UpgradeRosterResult {
        changed: true,
        dry_run: false,
        backup_path: Some(backup_path),
        diff_lines: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_CATALOG: &str = "{\"schemaVersion\":1,\"engines\":\
        {\"fake\":{\"subcli\":{\"canSpawn\":true,\"canBeSubcli\":true,\"efforts\":[\"low\",\"high\"]}},\
        \"plain\":{}}}";

    fn write_engines_json(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("engines.json");
        std::fs::write(&path, body).expect("write catalog");
        path
    }

    #[test]
    fn load_engine_specs_from_catalog_parses_live_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_engines_json(dir.path(), VALID_CATALOG);
        let specs = load_engine_specs_from_catalog(&path).expect("valid catalog loads");
        let fake = &specs["fake"];
        let cap = fake.subcli.as_ref().expect("fake has subcli cap");
        assert!(cap.can_spawn);
        assert!(cap.can_be_subcli);
        assert_eq!(
            cap.efforts,
            Some(vec!["low".to_string(), "high".to_string()])
        );
        assert_eq!(specs["plain"].subcli, None);
    }

    #[test]
    fn load_engine_specs_from_catalog_rejects_corrupt_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        for body in [
            "{not json",
            "[]",
            "\"text\"",
            "{\"schemaVersion\":1}",
            "{\"engines\":[]}",
            "{\"engines\":{\"x\":42}}",
            "{\"engines\":{\"x\":{\"subcli\":{\"canSpawn\":\"yes\"}}}}",
            "{\"engines\":{\"x\":{\"subcli\":{\"efforts\":[1]}}}}",
        ] {
            let path = write_engines_json(dir.path(), body);
            let err = load_engine_specs_from_catalog(&path)
                .expect_err("corrupt catalog must error, never fall back silently");
            assert!(
                err.to_string().contains("engines.json catalog"),
                "error must name the catalog ({body}): {err}"
            );
        }
        let missing = dir.path().join("absent").join("engines.json");
        let err = load_engine_specs_from_catalog(&missing).expect_err("missing catalog errors");
        assert!(err.to_string().contains("engines.json catalog"), "{err}");
    }

    #[test]
    fn load_engine_specs_from_explicit_root() {
        let root = tempfile::tempdir().expect("tempdir");
        // No scripts/engines.json under the explicit root -> clear error.
        let err = load_engine_specs_from_root(root.path()).expect_err("missing catalog errors");
        assert!(err.to_string().contains("not found"), "{err}");
        // Present and valid -> parsed deterministically from the root.
        let scripts = root.path().join("scripts");
        std::fs::create_dir_all(&scripts).expect("mkdir scripts");
        write_engines_json(&scripts, VALID_CATALOG);
        let specs = load_engine_specs_from_root(root.path()).expect("root catalog loads");
        assert!(specs.contains_key("fake"));
        // Present but corrupt -> clear error (no baseline fallback).
        write_engines_json(&scripts, "{corrupt");
        let err = load_engine_specs_from_root(root.path()).expect_err("corrupt root catalog");
        assert!(err.to_string().contains("engines.json catalog"), "{err}");
    }

    #[test]
    fn resolve_engines_json_path_prefers_env_then_root() {
        let root = tempfile::tempdir().expect("tempdir");
        let scripts = root.path().join("scripts");
        std::fs::create_dir_all(&scripts).expect("mkdir scripts");
        let catalog = write_engines_json(&scripts, VALID_CATALOG);
        let empty_env: HashMap<String, String> = HashMap::new();
        // Explicit root wins over manifest/exe discovery.
        assert_eq!(
            resolve_engines_json_path_with_env(Some(root.path()), &empty_env),
            Some(catalog.clone())
        );
        // Env override (trimmed) wins over the explicit root.
        let mut env = HashMap::new();
        env.insert(
            ENGINES_JSON_ENV.to_string(),
            "  /tmp/elsewhere-engines.json  ".to_string(),
        );
        assert_eq!(
            resolve_engines_json_path_with_env(Some(root.path()), &env),
            Some(PathBuf::from("/tmp/elsewhere-engines.json"))
        );
        let _ = catalog;
    }


    #[test]
    fn native_id_safe_rejects_question_mark() {
        assert!(!native_id_safe("?"));
    }
}
