//! Test-mode write guard — full port of `scripts/test-guard.mjs`.
//!
//! Contract (identical to the JS original):
//! - Non-test mode (`CODINGHUB_TEST !== '1'` and no `NODE_TEST_CONTEXT`)
//!   makes every assertion return immediately with zero disk I/O.
//! - In test mode, writes to real host-registered project roots and to
//!   the real registry file (plus `.lock` / `.tmp-*` / `.seed-*`
//!   companions) are refused. The real registry is always the host
//!   `~/.config/codinghub/projects.json` (passwd home + `$HOME` home);
//!   `CODINGHUB_TEST_REAL_REGISTRY` only *appends* a test registry.
//! - `CODINGHUB_TEST_GUARD_DISABLE=1` disables the guard entirely.
//!
//! Every function takes an optional injected env map (`None` reads the
//! process environment), mirroring the JS `env = process.env` parameter
//! while keeping tests free of process-env mutation races. The
//! `*_with_env` wrappers at the bottom of this module take a required
//! `&HashMap<String, String>` env map and delegate to the `Option` forms
//! with `Some(env)`; passing `None` to an `Option` form is the thin shell
//! that reads the process environment (via [`process_env`]).

use crate::path_util::{normalize_path, resolve_absolute};
use codinghub_rpc_types::{CoreRpcError, codes, runtime_dir::{default_fallback_runtime_dir, default_herdr_socket, has_usable_run_user_dir}};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Collect the process environment into a map (lossy UTF-8).
pub fn process_env() -> HashMap<String, String> {
    std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().to_string(), v.to_string_lossy().to_string()))
        .collect()
}

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> String {
    match env {
        Some(map) => map.get(key).cloned().unwrap_or_default(),
        None => std::env::var(key).unwrap_or_default(),
    }
}

fn env_trimmed(env: Option<&HashMap<String, String>>, key: &str) -> String {
    env_get(env, key).trim().to_string()
}

/// Resolve the effective env map: the injected map, or the process env.
fn effective_env(env: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    match env {
        Some(map) => map.clone(),
        None => process_env(),
    }
}

/// JS `isTestMode(env)`: `CODINGHUB_TEST_GUARD_DISABLE=1` forces false;
/// otherwise `CODINGHUB_TEST=1` or a non-empty `NODE_TEST_CONTEXT` counts.
pub fn is_test_mode(env: Option<&HashMap<String, String>>) -> bool {
    if env_trimmed(env, "CODINGHUB_TEST_GUARD_DISABLE") == "1" {
        return false;
    }
    env_trimmed(env, "CODINGHUB_TEST") == "1" || !env_trimmed(env, "NODE_TEST_CONTEXT").is_empty()
}

/// True when `home` points inside a formal `<host_home>/.agent-panel/<slot>`
/// account/instance directory; excludes arbitrary `.agent-panel/tmp-*` dirs.
pub fn is_agent_panel_account_home(home: &Path) -> bool {
    if home.as_os_str().is_empty() {
        return false;
    }
    let host = host_home();
    if host.as_os_str().is_empty() {
        return false;
    }
    let panel = safe_realpath(&host.join(".agent-panel"));
    let abs = safe_realpath(home);
    let Ok(rel) = abs.strip_prefix(&panel) else {
        return false;
    };
    let Some(first) = rel.components().next().and_then(|c| c.as_os_str().to_str()) else {
        return false;
    };
    matches!(
        first,
        "instances"
            | "antigravity-accounts"
            | "claude-accounts"
            | "codex-accounts"
            | "accounts"
            | "zcode"
    )
}

/// Resolve the active `projects.json` registry path.
/// Explicit `CODINGHUB_PROJECTS_FILE` / `MULTI_CLI_PROJECTS_FILE` wins;
/// otherwise `<HOME>/.config/codinghub/projects.json`, except secondary
/// account seats (`HOME` under `<host_home>/.agent-panel/`) always use the
/// real host registry `<host_home>/.config/codinghub/projects.json`.
pub fn effective_registry_path(env: Option<&HashMap<String, String>>) -> PathBuf {
    for key in ["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"] {
        let val = env_trimmed(env, key);
        if !val.is_empty() {
            return PathBuf::from(val);
        }
    }
    let env_home = env_trimmed(env, "HOME");
    let base = if env_home.is_empty() || is_agent_panel_account_home(Path::new(&env_home)) {
        host_home()
    } else {
        PathBuf::from(env_home)
    };
    base.join(".config").join("codinghub").join("projects.json")
}

/// True when HOME / sockets / registry clearly point away from the
/// production host defaults. `CODINGHUB_TEST_GUARD_DISABLE=1` wins.
pub fn is_isolated_runtime(env: Option<&HashMap<String, String>>) -> bool {
    is_isolated_runtime_with_run_user(env, Path::new("/run/user"))
}

fn is_isolated_runtime_with_run_user(env: Option<&HashMap<String, String>>, run_user_base: &Path) -> bool {
    let map = effective_env(env);
    let get = |k: &str| map.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    if get("CODINGHUB_TEST_GUARD_DISABLE") == "1" { return false; }
    if is_test_mode(Some(&map)) { return true; }
    let differs = |v: String, p: PathBuf| !v.is_empty() && safe_realpath(Path::new(&v)) != safe_realpath(&p);
    let uid = current_uid();
    let host_home = host_home();
    let host_registry = host_home.join(".config/codinghub/projects.json");
    let (core_default, herdr_default) = if has_usable_run_user_dir(uid, run_user_base) {
        (PathBuf::from(format!("/run/user/{uid}/codinghub-core.sock")), PathBuf::from(format!("/run/user/{uid}/herdr-core/default.sock")))
    } else {
        let host_env: HashMap<String, String> = ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "HC_SESSION"].into_iter()
            .filter_map(|k| map.get(k).map(|v| (k.to_string(), v.clone())))
            .chain([("HOME".to_string(), host_home.to_string_lossy().into_owned())]).collect();
        (default_fallback_runtime_dir(&host_env).join("codinghub-core.sock"), default_herdr_socket(&host_env))
    };
    let env_home = get("HOME");
    let home_isolated = differs(env_home.clone(), host_home) && !is_agent_panel_account_home(Path::new(&env_home));
    home_isolated
        || differs(get("CODINGHUB_CORE_SOCK"), core_default)
        || differs(get("CODINGHUB_PROJECTS_FILE"), host_registry.clone())
        || differs(get("MULTI_CLI_PROJECTS_FILE"), host_registry)
        || differs(get("HERDR_CORE_SOCKET"), herdr_default.clone())
        || differs(get("HC_SOCKET"), herdr_default)
}

/// JS `safeRealpath(targetPath)`: `canonicalize` when the target exists;
/// otherwise walk up to the nearest existing ancestor, canonicalize it,
/// and re-append the missing tail. Falls back to the resolved path.
pub fn safe_realpath(target: &Path) -> PathBuf {
    let resolved = resolve_absolute(target);
    if let Ok(real) = std::fs::canonicalize(&resolved) {
        return real;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match current.parent() {
            None => return resolved,
            Some(parent) if parent == current => return resolved,
            Some(parent) => {
                if let Some(name) = current.file_name() {
                    missing.push(name.to_os_string());
                }
                current = parent.to_path_buf();
                if let Ok(real) = std::fs::canonicalize(&current) {
                    let mut out = real;
                    for part in missing.iter().rev() {
                        out.push(part);
                    }
                    return normalize_path(&out);
                }
            }
        }
    }
}

/// Host home from the passwd entry for the real uid (`userInfo().homedir`
/// in JS). Falls back to `$HOME`.
fn host_home() -> PathBuf {
    let uid = current_uid();
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() >= 6
                && fields.get(2).and_then(|u| u.parse::<u32>().ok()) == Some(uid)
                && !fields[5].trim().is_empty()
            {
                return PathBuf::from(fields[5].trim());
            }
        }
    }
    homedir()
}

/// `os.homedir()` with an optional injected env map: env `$HOME` wins
/// (trimmed, non-empty), else the passwd home. `None` reads process env.
pub fn home_dir_path(env: Option<&HashMap<String, String>>) -> PathBuf {
    let home = env_trimmed(env, "HOME");
    if !home.is_empty() {
        return PathBuf::from(home);
    }
    homedir()
}

/// JS `homedir()`: `$HOME` when set, else the passwd home.
fn homedir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.trim().is_empty() {
        return PathBuf::from(home.trim());
    }
    // Last resort: passwd lookup by uid (also covers a cleared $HOME).
    let uid = current_uid();
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() >= 6
                && fields.get(2).and_then(|u| u.parse::<u32>().ok()) == Some(uid)
                && !fields[5].trim().is_empty()
            {
                return PathBuf::from(fields[5].trim());
            }
        }
    }
    PathBuf::from("/")
}

/// Real uid from `/proc/self/status` (`Uid:` first field), default 1000.
fn current_uid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:")
                && let Some(first) = rest.split_whitespace().next()
                && let Ok(uid) = first.parse::<u32>()
            {
                return uid;
            }
        }
    }
    1000
}

/// JS `getRealRegistryPaths(env)`: passwd-home and `$HOME` registry paths
/// always present (deduped by safe realpath), plus any non-empty
/// `CODINGHUB_TEST_REAL_REGISTRY` injection appended.
pub fn get_real_registry_paths(env: Option<&HashMap<String, String>>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    // C1786: only the host passwd home is authoritative for the real
    // registry; a fake isolated `HOME` must never smuggle its own file in.
    let real_home = host_home();
    let real_home = if real_home.as_os_str().is_empty() {
        homedir()
    } else {
        real_home
    };
    candidates.push(
        real_home
            .join(".config")
            .join("codinghub")
            .join("projects.json"),
    );
    let injected = env_trimmed(env, "CODINGHUB_TEST_REAL_REGISTRY");
    if !injected.is_empty() {
        candidates.push(PathBuf::from(injected));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for candidate in candidates {
        if candidate.as_os_str().is_empty() {
            continue;
        }
        let abs = safe_realpath(&candidate);
        if seen.insert(abs.clone()) {
            out.push(abs);
        }
    }
    out
}

/// Read `projects[].dir` absolute entries from one registry file.
/// Missing / corrupt files are silently ignored (JS behavior).
fn read_registry_project_dirs(registry_path: &Path) -> Vec<PathBuf> {
    let Ok(raw) = std::fs::read_to_string(registry_path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(list) = parsed.get("projects").and_then(|p| p.as_array()) {
        for entry in list {
            if let Some(dir) = entry.get("dir").and_then(|d| d.as_str()) {
                let trimmed = dir.trim();
                if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
                    out.push(PathBuf::from(trimmed));
                }
            }
        }
    }
    out
}

/// JS `listRealRegisteredRoots(env)`: every legit absolute
/// `projects[].dir` from all real registries, safe-realpath normalized
/// and deduped.
pub fn list_real_registered_roots(env: Option<&HashMap<String, String>>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for registry_path in get_real_registry_paths(env) {
        for dir in read_registry_project_dirs(&registry_path) {
            let abs = safe_realpath(&dir);
            if seen.insert(abs.clone()) {
                out.push(abs);
            }
        }
    }
    out
}

/// JS `isRealRegisteredRoot(target, env)`: the registered root containing
/// `target` (or `target` itself), else `None`.
pub fn is_real_registered_root(
    target: &Path,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    if target.as_os_str().is_empty() {
        return None;
    }
    let target_abs = safe_realpath(target);
    list_real_registered_roots(env).into_iter().find(|proj_dir| {
        if target_abs != *proj_dir && !target_abs.starts_with(proj_dir) {
            return false;
        }
        // C1786: the project's own `tmp/` subtree is the sanctioned
        // isolated fixture area (same exemption as is_protected_host_path).
        let tmp_subdir = proj_dir.join("tmp");
        !(target_abs == tmp_subdir || target_abs.starts_with(&tmp_subdir))
    })
}

/// JS `isRealRegistryPath(target, env)`: hit when `target` is a real
/// registry file or a same-directory `.lock` / `.tmp-*` / `.seed-*`
/// companion; returns the registry path.
pub fn is_real_registry_path(
    target: &Path,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    if target.as_os_str().is_empty() {
        return None;
    }
    let target_abs = safe_realpath(target);
    for registry_path in get_real_registry_paths(env) {
        if target_abs == registry_path {
            return Some(registry_path);
        }
        if target_abs.parent() != registry_path.parent() {
            continue;
        }
        let target_name = target_abs
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let registry_name = registry_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let lock_name = format!("{registry_name}.lock");
        if target_name == lock_name
            || target_name.starts_with(&format!("{registry_name}.tmp-"))
            || target_name.starts_with(&format!("{registry_name}.seed-"))
        {
            return Some(registry_path);
        }
    }
    None
}

/// Test-guard block error (`TEST_GUARD_BLOCKED`, exit 3).
fn guard_error(message: String) -> CoreRpcError {
    CoreRpcError::new(codes::TEST_GUARD_BLOCKED, message, 3)
}

/// Build a coded error with an explicit exit code (JS `err.code = ...` sites).
fn make_error(code: &str, message: String, exit_code: i32) -> CoreRpcError {
    CoreRpcError::new(code, message, exit_code)
}

/// JS `assertWritableRoot(rootOrPath, op, env)`: in test mode, refuse
/// writes inside any real registered project. Non-test mode / empty path
/// is a no-op with zero disk I/O.
pub fn assert_writable_root(
    root_or_path: &Path,
    op: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<(), CoreRpcError> {
    if !is_test_mode(env) && !is_isolated_runtime(env) {
        return Ok(());
    }
    if root_or_path.as_os_str().is_empty() {
        return Ok(());
    }
    let target = safe_realpath(root_or_path);
    if let Some(matched) = is_real_registered_root(&target, env) {
        return Err(guard_error(format!(
            "[CODINGHUB_TEST_GUARD] 测试态（CODINGHUB_TEST=1）禁止写入真实已登记项目（{op}）: {} ∈ {}",
            target.display(),
            matched.display()
        )));
    }
    Ok(())
}

/// JS `assertWritableRegistry(registryPath, op, env)`: in test mode,
/// refuse writes to a real registry file or its companions.
pub fn assert_writable_registry(
    registry_path: &Path,
    op: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<(), CoreRpcError> {
    if !is_test_mode(env) && !is_isolated_runtime(env) {
        return Ok(());
    }
    if registry_path.as_os_str().is_empty() {
        return Ok(());
    }
    let target = safe_realpath(registry_path);
    if is_real_registry_path(&target, env).is_some() {
        return Err(guard_error(format!(
            "[CODINGHUB_TEST_GUARD] 测试态（CODINGHUB_TEST=1）禁止写入真实注册表（{op}）: {}",
            target.display()
        )));
    }
    Ok(())
}

/// JS `isTempRuntimePath(target)`: under `/tmp`, `/var/tmp`, or
/// `os.tmpdir()`. Absolute paths only.
pub fn is_temp_runtime_path(target: &Path) -> bool {
    if target.as_os_str().is_empty() || !target.is_absolute() {
        return false;
    }
    let abs = safe_realpath(target);
    let mut bases: Vec<PathBuf> = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    let sys_tmp = tmpdir();
    if sys_tmp.is_absolute() {
        bases.push(safe_realpath(&sys_tmp));
    }
    bases
        .iter()
        .any(|base| abs == *base || abs.starts_with(base))
}

/// JS `os.tmpdir()`: `$TMPDIR` when absolute, else `/tmp`.
fn tmpdir() -> PathBuf {
    let tmp = std::env::var("TMPDIR").unwrap_or_default();
    let trimmed = tmp.trim();
    if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        PathBuf::from("/tmp")
    }
}

/// JS `isIsolatedOrTestContext(env)`: test mode, or `$HOME` differs from
/// the passwd home (excluding real `<host_home>/.agent-panel/` accounts).
pub fn is_isolated_or_test_context(env: Option<&HashMap<String, String>>) -> bool {
    if is_test_mode(env) {
        return true;
    }
    let env_home = env_trimmed(env, "HOME");
    if env_home.is_empty() || is_agent_panel_account_home(Path::new(&env_home)) {
        return false;
    }
    safe_realpath(Path::new(&env_home)) != safe_realpath(&host_home())
}

fn host_protected_dirs() -> Vec<PathBuf> {
    let uid = current_uid();
    let mut dirs = vec![PathBuf::from(format!("/run/user/{uid}"))];
    let home = host_home();
    if !home.as_os_str().is_empty() {
        let h = safe_realpath(&home);
        dirs.push(h.join(".local").join("share").join("codinghub"));
        dirs.push(h.join(".local").join("state").join("codinghub").join("run"));
        dirs.push(h.join(".config").join("codinghub"));
        dirs.push(h.join(".agent-panel"));
    }
    dirs.into_iter().map(|d| safe_realpath(&d)).collect()
}

/// JS `matchesHostProtectedPath(target)`: hit for
/// `/run/user/<uid>/codinghub-*` and the real
/// `~/.local/share/codinghub`, `~/.config/codinghub`, `~/.agent-panel`.
/// Absolute paths only; returns the matched base.
pub fn matches_host_protected_path(target: &Path) -> Option<PathBuf> {
    if target.as_os_str().is_empty() || !target.is_absolute() {
        return None;
    }
    let abs = safe_realpath(target);
    let uid = current_uid();
    let run_user = safe_realpath(Path::new(&format!("/run/user/{uid}")));
    if abs == run_user || abs.starts_with(&run_user) {
        let rel = abs.strip_prefix(&run_user).unwrap_or_else(|_| Path::new(""));
        let rel_str = rel.to_string_lossy();
        if rel_str.is_empty() || rel_str.starts_with("codinghub-") {
            return Some(run_user);
        }
    }
    host_protected_dirs()
        .into_iter()
        .skip(1)
        .find(|dir| abs == *dir || abs.starts_with(dir))
}

/// JS `assertIsolatedRuntimeDir(op, env, explicitSocketPath)`.
pub fn assert_isolated_runtime_dir(
    op: &str,
    env: Option<&HashMap<String, String>>,
    explicit_socket_path: &Path,
) -> Result<(), CoreRpcError> {
    let test_mode = is_test_mode(env);
    let isolated = is_isolated_or_test_context(env);
    if !isolated {
        return Ok(());
    }
    let env_map = effective_env(env);
    let xdg = env_map
        .get("XDG_RUNTIME_DIR")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if test_mode && (xdg.is_empty() || !is_temp_runtime_path(Path::new(&xdg))) {
        return Err(make_error(
            "E_RUNTIME_DIR_NOT_ISOLATED",
            format!(
                "[CODINGHUB_TEST_GUARD] 测试态（CODINGHUB_TEST=1）启动 {op} 时 XDG_RUNTIME_DIR 必须是临时目录（/tmp 或 /var/tmp 下），当前值：{}",
                if xdg.is_empty() { "(未设置)" } else { &xdg }
            ),
            3,
        ));
    }
    if !xdg.is_empty()
        && let Some(hit) = matches_host_protected_path(Path::new(&xdg))
    {
            return Err(make_error(
                "E_RUNTIME_DIR_NOT_ISOLATED",
                format!(
                    "[CODINGHUB_TEST_GUARD] 隔离/测试环境启动 {op} 时禁止使用宿主运行目录：{}（命中 {}）",
                    xdg,
                    hit.display()
                ),
                3,
            ));
    }
    if !explicit_socket_path.as_os_str().is_empty() {
        let sock = explicit_socket_path;
        if matches_host_protected_path(sock).is_some()
            || (test_mode && !is_temp_runtime_path(sock))
        {
            return Err(make_error(
                "E_RUNTIME_SOCK_NOT_ISOLATED",
                format!(
                    "[CODINGHUB_TEST_GUARD] 隔离/测试环境启动 {op} 时禁止访问宿主 socket/状态路径：{}",
                    sock.display()
                ),
                3,
            ));
        }
    }
    Ok(())
}

/// JS `resolveProtectedRoots(env)` result.
#[derive(Debug, Clone)]
pub struct ProtectedRoots {
    /// Real passwd home (safe-realpath), empty when unknown.
    pub real_home: PathBuf,
    /// Real uid.
    pub uid: u32,
    /// Protected host dirs (`.config/codinghub`, `.local/share/codinghub`,
    /// `.agent-panel` under the real home).
    pub dirs: Vec<PathBuf>,
    /// Run-user prefixes (`/run/user/<uid>/codinghub-`).
    pub prefixes: Vec<PathBuf>,
    /// Real registered project roots.
    pub project_roots: Vec<PathBuf>,
}

fn get_real_host_identity() -> (PathBuf, u32) {
    let uid = current_uid();
    let home = host_home();
    let real_home = if home.as_os_str().is_empty() {
        PathBuf::new()
    } else {
        safe_realpath(&home)
    };
    (real_home, uid)
}

/// JS `resolveProtectedRoots(env)`.
pub fn resolve_protected_roots(env: Option<&HashMap<String, String>>) -> ProtectedRoots {
    let (real_home, uid) = get_real_host_identity();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if !real_home.as_os_str().is_empty() {
        let subs: &[&[&str]] = &[
            &[".config", "codinghub"],
            &[".local", "share", "codinghub"],
            &[".local", "state", "codinghub", "run"],
            &[".agent-panel"],
        ];
        for sub in subs {
            let mut p = real_home.clone();
            for part in *sub {
                p.push(part);
            }
            let abs = safe_realpath(&p);
            if !dirs.contains(&abs) {
                dirs.push(abs);
            }
        }
    }
    let run_user = safe_realpath(Path::new(&format!("/run/user/{uid}")));
    let prefixes = vec![run_user.join("codinghub-")];
    let mut project_roots: Vec<PathBuf> = Vec::new();
    for proj_dir in list_real_registered_roots(env) {
        if !project_roots.contains(&proj_dir) {
            project_roots.push(proj_dir);
        }
    }
    ProtectedRoots {
        real_home,
        uid,
        dirs,
        prefixes,
        project_roots,
    }
}

/// JS `isProtectedHostPath(target, env)`: protected dir / run prefix /
/// registered project root hit (the project's own `tmp/` is exempt).
pub fn is_protected_host_path(target: &Path, env: Option<&HashMap<String, String>>) -> bool {
    if target.as_os_str().is_empty() {
        return false;
    }
    let abs = safe_realpath(target);
    let roots = resolve_protected_roots(env);
    for prefix in &roots.prefixes {
        if abs.starts_with(prefix) {
            return true;
        }
    }
    for dir in &roots.dirs {
        if abs == *dir || abs.starts_with(dir) {
            return true;
        }
    }
    for proj_dir in &roots.project_roots {
        if abs == *proj_dir || abs.starts_with(proj_dir) {
            let tmp_subdir = proj_dir.join("tmp");
            if abs == tmp_subdir || abs.starts_with(&tmp_subdir) {
                return false;
            }
            return true;
        }
    }
    if is_temp_runtime_path(&abs) {
        return false;
    }
    false
}

/// JS `assertTestWriteAllowed(targetPath, {label, env})`: test-mode write
/// assertion over protected host paths (`TEST_GUARD_BLOCKED`).
pub fn assert_test_write_allowed(
    target: &Path,
    label: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<(), CoreRpcError> {
    if !is_test_mode(env) && !is_isolated_runtime(env) {
        return Ok(());
    }
    if target.as_os_str().is_empty() {
        return Ok(());
    }
    if is_protected_host_path(target, env) {
        return Err(guard_error(format!(
            "[TEST_GUARD_BLOCKED] 测试态禁止写入真实宿主受保护路径（{label}）: {}",
            safe_realpath(target).display()
        )));
    }
    Ok(())
}

/// Explicit-env core: JS `isTestMode(env)` evaluated against the given map only.
pub fn is_test_mode_with_env(env: &HashMap<String, String>) -> bool {
    is_test_mode(Some(env))
}

/// Explicit-env core: [`home_dir_path`] against the given map only ($HOME
/// from the map, else the passwd/process homedir fallback of JS `homedir()`).
pub fn home_dir_path_with_env(env: &HashMap<String, String>) -> PathBuf {
    home_dir_path(Some(env))
}

/// Explicit-env core: [`get_real_registry_paths`] against the given map only.
pub fn get_real_registry_paths_with_env(env: &HashMap<String, String>) -> Vec<PathBuf> {
    get_real_registry_paths(Some(env))
}

/// Explicit-env core: [`list_real_registered_roots`] against the given map only.
pub fn list_real_registered_roots_with_env(env: &HashMap<String, String>) -> Vec<PathBuf> {
    list_real_registered_roots(Some(env))
}

/// Explicit-env core: [`is_real_registered_root`] against the given map only.
pub fn is_real_registered_root_with_env(
    target: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    is_real_registered_root(target, Some(env))
}

/// Explicit-env core: [`is_real_registry_path`] against the given map only.
pub fn is_real_registry_path_with_env(
    target: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    is_real_registry_path(target, Some(env))
}

/// Explicit-env core: [`assert_writable_root`] against the given map only.
pub fn assert_writable_root_with_env(
    root_or_path: &Path,
    op: &str,
    env: &HashMap<String, String>,
) -> Result<(), CoreRpcError> {
    assert_writable_root(root_or_path, op, Some(env))
}

/// Explicit-env core: [`assert_writable_registry`] against the given map only.
pub fn assert_writable_registry_with_env(
    registry_path: &Path,
    op: &str,
    env: &HashMap<String, String>,
) -> Result<(), CoreRpcError> {
    assert_writable_registry(registry_path, op, Some(env))
}

/// Explicit-env core: [`is_isolated_or_test_context`] against the given map only.
pub fn is_isolated_or_test_context_with_env(env: &HashMap<String, String>) -> bool {
    is_isolated_or_test_context(Some(env))
}

/// Explicit-env core: [`is_isolated_runtime`] against the given map only.
pub fn is_isolated_runtime_with_env(env: &HashMap<String, String>) -> bool {
    is_isolated_runtime(Some(env))
}

/// Explicit-env core: [`assert_isolated_runtime_dir`] against the given map only.
pub fn assert_isolated_runtime_dir_with_env(
    op: &str,
    env: &HashMap<String, String>,
    explicit_socket_path: &Path,
) -> Result<(), CoreRpcError> {
    assert_isolated_runtime_dir(op, Some(env), explicit_socket_path)
}

/// Explicit-env core: [`resolve_protected_roots`] against the given map only.
pub fn resolve_protected_roots_with_env(env: &HashMap<String, String>) -> ProtectedRoots {
    resolve_protected_roots(Some(env))
}

/// Explicit-env core: [`is_protected_host_path`] against the given map only.
pub fn is_protected_host_path_with_env(target: &Path, env: &HashMap<String, String>) -> bool {
    is_protected_host_path(target, Some(env))
}

/// Explicit-env core: [`assert_test_write_allowed`] against the given map only.
pub fn assert_test_write_allowed_with_env(
    target: &Path,
    label: &str,
    env: &HashMap<String, String>,
) -> Result<(), CoreRpcError> {
    assert_test_write_allowed(target, label, Some(env))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn is_test_mode_matrix() {
        assert!(is_test_mode(Some(&env(&[("CODINGHUB_TEST", "1")]))));
        assert!(is_test_mode(Some(&env(&[("CODINGHUB_TEST", " 1 ")]))));
        assert!(is_test_mode(Some(&env(&[("NODE_TEST_CONTEXT", "child-v8")]))));
        assert!(!is_test_mode(Some(&env(&[("CODINGHUB_TEST", "0")]))));
        assert!(!is_test_mode(Some(&env(&[]))));
        assert!(!is_test_mode(Some(&env(&[("CODINGHUB_TEST", "1"), ("CODINGHUB_TEST_GUARD_DISABLE", "1")]))));
    }

    #[test]
    fn with_env_cores_match_option_forms() {
        let e = env(&[("CODINGHUB_TEST", "1")]);
        assert!(is_test_mode_with_env(&e));
        assert_eq!(is_test_mode_with_env(&e), is_test_mode(Some(&e)));
        let off = env(&[("CODINGHUB_TEST", "1"), ("CODINGHUB_TEST_GUARD_DISABLE", "1")]);
        assert!(!is_test_mode_with_env(&off));
        assert_eq!(get_real_registry_paths_with_env(&e), get_real_registry_paths(Some(&e)));
        assert_eq!(resolve_protected_roots_with_env(&e).uid, resolve_protected_roots(Some(&e)).uid);
        assert!(assert_writable_root_with_env(Path::new("/tmp/x"), "op", &e).is_ok());
    }

    #[test]
    fn assert_writable_root_rejects_registered_project_in_test_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("projects.json");
        let project = dir.path().join("real-project");
        std::fs::create_dir_all(&project).expect("mkdir");
        std::fs::write(&registry, serde_json::json!({"projects":[{"dir": project.to_string_lossy()}]}).to_string()).expect("write registry");
        let injected = registry.to_string_lossy().to_string();
        let test_env = env(&[("CODINGHUB_TEST", "1"), ("CODINGHUB_TEST_REAL_REGISTRY", &injected)]);
        // Inside the registered project -> refused.
        let err = assert_writable_root(&project.join("work"), "schedules.writeStore", Some(&test_env))
            .expect_err("must reject");
        assert_eq!(err.code, "TEST_GUARD_BLOCKED");
        assert!(err.message.contains("禁止写入真实已登记项目"), "{err}");
        // Non-test mode -> no-op.
        let live_env = env(&[("CODINGHUB_TEST_REAL_REGISTRY", &injected)]);
        assert!(assert_writable_root(&project, "op", Some(&live_env)).is_ok());
        // Unrelated path in test mode -> allowed.
        let other = dir.path().join("scratch");
        assert!(assert_writable_root(&other, "op", Some(&test_env)).is_ok());
        // Guard-disable override -> allowed.
        let disabled = env(&[("CODINGHUB_TEST", "1"), ("CODINGHUB_TEST_GUARD_DISABLE", "1"), ("CODINGHUB_TEST_REAL_REGISTRY", &injected)]);
        assert!(assert_writable_root(&project, "op", Some(&disabled)).is_ok());
    }

    #[test]
    fn registry_companion_paths_detected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("projects.json");
        std::fs::write(&registry, "{\"projects\":[]}").expect("write");
        let injected = registry.to_string_lossy().to_string();
        let e = env(&[("CODINGHUB_TEST_REAL_REGISTRY", &injected)]);
        let companion = dir.path().join("projects.json.lock");
        assert!(is_real_registry_path(&companion, Some(&e)).is_some());
        let companion2 = dir.path().join("projects.json.tmp-123");
        assert!(is_real_registry_path(&companion2, Some(&e)).is_some());
        let other = dir.path().join("other.json");
        assert!(is_real_registry_path(&other, Some(&e)).is_none());
        let err = assert_writable_registry(&registry, "registry", Some(&env(&[("CODINGHUB_TEST", "1"), ("CODINGHUB_TEST_REAL_REGISTRY", &injected)]))).expect_err("must reject registry write");
        assert!(err.message.contains("禁止写入真实注册表"), "{err}");
    }

    #[test]
    fn is_isolated_runtime_matrix() {
        let uid = current_uid();
        let home = host_home().to_string_lossy().to_string();
        let host_reg = format!("{home}/.config/codinghub/projects.json");
        let default_core = format!("/run/user/{uid}/codinghub-core.sock");
        let default_herdr = format!("/run/user/{uid}/herdr-core/default.sock");
        // 1) systemd core + 5) explicit default sockets -> production (not isolated)
        let prod = env(&[("HOME", &home), ("CODINGHUB_CORE_SOCK", &default_core), ("CODINGHUB_PROJECTS_FILE", &host_reg), ("HERDR_CORE_SOCKET", &default_herdr), ("HC_SOCKET", &default_herdr), ("CODINGHUB_WEBD_PORT", "7320")]);
        assert!(!is_isolated_runtime(Some(&prod)));
        assert!(!is_isolated_runtime_with_env(&prod));
        assert!(!is_isolated_runtime(Some(&HashMap::new())));
        // 2) secondary account seat (HOME under <host_home>/.agent-panel/) -> production + real registry
        let sub_acct_home = format!("{home}/.agent-panel/antigravity-accounts/slot2");
        let sub_acct_env = env(&[("HOME", &sub_acct_home)]);
        assert!(!is_isolated_runtime(Some(&sub_acct_env)));
        assert!(!is_isolated_or_test_context(Some(&sub_acct_env)));
        assert_eq!(safe_realpath(&effective_registry_path(Some(&sub_acct_env))), safe_realpath(Path::new(&host_reg)));
        let sub_inst_home = format!("{home}/.agent-panel/instances/seat-b");
        assert!(!is_isolated_runtime(Some(&env(&[("HOME", &sub_inst_home)]))));
        let panel_tmp = format!("{home}/.agent-panel/tmp-test");
        assert!(is_isolated_runtime(Some(&env(&[("HOME", &panel_tmp)]))));
        assert!(is_isolated_runtime(Some(&env(&[("HOME", "/tmp/fake/.agent-panel/slot2")]))));
        // 3) subcli copy/worktree (CODINGHUB_WORKTREE_PORT + inherited host HOME) -> production
        let subcli_wt = env(&[("HOME", &home), ("CODINGHUB_WORKTREE_PORT", "19421")]);
        assert!(!is_isolated_runtime(Some(&subcli_wt)));
        // 4) custom port installs -> production (never hardcode 7320)
        for key in ["CODINGHUB_WEBD_PORT", "CODINGHUB_PORT", "INITIALIZER_PORT"] {
            assert!(!is_isolated_runtime(Some(&env(&[(key, "7399")]))), "{key}");
            assert!(!is_isolated_runtime(Some(&env(&[(key, "7320")]))), "{key}");
        }
        // Genuine isolation signals
        assert!(is_isolated_runtime(Some(&env(&[("HOME", "/tmp/c1786-fake-home")]))));
        assert!(is_isolated_runtime(Some(&env(&[("CODINGHUB_CORE_SOCK", "/tmp/c1786-core.sock")]))));
        assert!(is_isolated_runtime(Some(&env(&[("CODINGHUB_PROJECTS_FILE", "/tmp/c1786-projects.json")]))));
        assert!(is_isolated_runtime(Some(&env(&[("MULTI_CLI_PROJECTS_FILE", "/tmp/c1786-projects.json")]))));
        assert!(is_isolated_runtime(Some(&env(&[("HERDR_CORE_SOCKET", "/tmp/c1786-herdr.sock")]))));
        assert!(is_isolated_runtime(Some(&env(&[("HC_SOCKET", "/tmp/c1786-herdr.sock")]))));
        assert!(is_isolated_runtime(Some(&env(&[("CODINGHUB_TEST", "1")]))));
        assert!(is_isolated_runtime_with_env(&env(&[("CODINGHUB_TEST", "1")])));
        let disabled = env(&[("HOME", "/tmp/c1786-fake-home"), ("CODINGHUB_TEST", "1"), ("CODINGHUB_TEST_GUARD_DISABLE", "1")]);
        assert!(!is_isolated_runtime(Some(&disabled)));
    }

    #[test]
    fn isolated_runtime_protects_real_root_without_test_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("host-projects.json");
        let project = dir.path().join("real-project");
        std::fs::create_dir_all(project.join("tmp")).expect("mkdir");
        std::fs::write(
            &registry,
            serde_json::json!({"projects":[{"dir": project.to_string_lossy()}]}).to_string(),
        )
        .expect("write registry");
        let injected = registry.to_string_lossy().to_string();
        let iso = env(&[
            ("HOME", "/tmp/c1786-fake-home"),
            ("CODINGHUB_TEST_REAL_REGISTRY", &injected),
        ]);
        assert!(!is_test_mode(Some(&iso)));
        assert!(is_isolated_runtime(Some(&iso)));
        let err = assert_writable_root(&project.join("ledger"), "op", Some(&iso))
            .expect_err("isolated runtime must auto-protect real root");
        assert_eq!(err.code, "TEST_GUARD_BLOCKED");
        assert!(
            assert_writable_root(&project.join("tmp/fixture"), "op", Some(&iso)).is_ok(),
            "project tmp fixture stays writable"
        );
        let err = assert_writable_registry(&registry, "op", Some(&iso))
            .expect_err("isolated runtime must protect real registry");
        assert_eq!(err.code, "TEST_GUARD_BLOCKED");
        assert!(assert_test_write_allowed(&project.join("work"), "op", Some(&iso)).is_err());
        // A fake HOME registry is not mistaken for the host real registry.
        let fake_home = dir.path().join("fake-home");
        let fake_registry = fake_home.join(".config/codinghub/projects.json");
        std::fs::create_dir_all(fake_registry.parent().unwrap()).expect("mkdir");
        let fake_home_s = fake_home.to_string_lossy().to_string();
        let fake_env = env(&[("HOME", &fake_home_s)]);
        assert!(
            !get_real_registry_paths(Some(&fake_env))
                .contains(&safe_realpath(&fake_registry))
        );
    }

    #[test]
    fn temp_and_protected_path_helpers() {
        assert!(is_temp_runtime_path(Path::new("/tmp/x/y")));
        assert!(!is_temp_runtime_path(Path::new("relative/x")));
        assert!(!is_temp_runtime_path(Path::new("")));
        let uid = current_uid();
        let hit = format!("/run/user/{uid}/codinghub-abc/sock");
        assert!(matches_host_protected_path(Path::new(&hit)).is_some());
        let root = resolve_protected_roots(Some(&env(&[])));
        assert!(!root.prefixes.is_empty());
        assert!(root.uid > 0);
    }

    fn host_prod_env(home: &str, core: &str, herdr: &str) -> HashMap<String, String> {
        env(&[("HOME", home), ("CODINGHUB_PROJECTS_FILE", &format!("{home}/.config/codinghub/projects.json")), ("CODINGHUB_CORE_SOCK", core), ("HERDR_CORE_SOCKET", herdr), ("HC_SOCKET", herdr)])
    }
    #[test]
    fn fallback_runtime_matches_host_fallback_without_run_user() {
        let td = tempfile::tempdir().expect("tempdir");
        let (no_run, hs) = (td.path().join("no-run-user"), host_home().to_string_lossy().to_string());
        let he = HashMap::from([("HOME".to_string(), hs.clone())]);
        let fallback = default_fallback_runtime_dir(&he);
        let core = fallback.join("codinghub-core.sock").to_string_lossy().to_string();
        let herdr = default_herdr_socket(&he).to_string_lossy().to_string();
        let mut prod = host_prod_env(&hs, &core, &herdr);
        prod.insert("XDG_RUNTIME_DIR".into(), fallback.to_string_lossy().into_owned());
        assert!(!is_isolated_runtime_with_run_user(Some(&prod), &no_run));
        let cfg = td.path().join("cfg");
        std::fs::create_dir_all(cfg.join("herdr-core")).unwrap();
        std::fs::write(cfg.join("herdr-core/config.toml"), "socket = \"/tmp/fallback-from-config.sock\"\n").unwrap();
        let mut cfg_env = host_prod_env(&hs, &core, "/tmp/fallback-from-config.sock");
        cfg_env.insert("XDG_CONFIG_HOME".into(), cfg.to_string_lossy().into_owned());
        assert!(!is_isolated_runtime_with_run_user(Some(&cfg_env), &no_run));
    }
    #[test]
    fn no_run_user_still_treats_fake_home_or_elsewhere_sockets_as_isolated() {
        let td = tempfile::tempdir().expect("tempdir");
        let (no_run, fake) = (td.path().join("no-run-user"), td.path().join("fake-home").to_string_lossy().to_string());
        let e = env(&[("HOME", &fake), ("CODINGHUB_TEST", "1"), ("HC_SOCKET", "/tmp/fake-herdr.sock"), ("HERDR_CORE_SOCKET", "/tmp/fake-herdr.sock"), ("CODINGHUB_CORE_SOCK", "/tmp/fake-core.sock"), ("CODINGHUB_PROJECTS_FILE", "/tmp/fake-projects.json")]);
        assert!(is_isolated_runtime_with_run_user(Some(&e), &no_run));
        assert!(is_isolated_runtime_with_run_user(Some(&env(&[("HOME", &fake)])), &no_run));
    }
    #[test]
    fn writable_run_user_matches_systemd_default_logic() {
        let (td, uid) = (tempfile::tempdir().expect("tempdir"), current_uid());
        let base = td.path().join("run-user");
        let run_user = base.join(uid.to_string());
        std::fs::create_dir_all(&run_user).unwrap();
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&run_user, std::fs::Permissions::from_mode(0o700)).unwrap(); }
        let hs = host_home().to_string_lossy().to_string();
        let prod = host_prod_env(&hs, &format!("/run/user/{uid}/codinghub-core.sock"), &format!("/run/user/{uid}/herdr-core/default.sock"));
        assert!(!is_isolated_runtime_with_run_user(Some(&prod), &base));
        let elsewhere = env(&[("HOME", &hs), ("CODINGHUB_CORE_SOCK", "/tmp/other-core.sock"), ("HERDR_CORE_SOCKET", "/tmp/other-herdr.sock")]);
        assert!(is_isolated_runtime_with_run_user(Some(&elsewhere), &base));
    }
}
