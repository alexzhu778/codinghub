//! Directory allowlist (port of `initializer/src/allowlist.mjs`, 133 lines).
//!
//! Semantics copied 1:1 from the JS:
//! - `INITIALIZER_ALLOWED_ROOTS` (colon separated, default `$HOME`);
//! - `/` is always rejected; browse/open may name the root itself, while
//!   scaffold/save target uses must be strictly under a root;
//! - symlink-escape pre-check: the nearest existing ancestor of the target
//!   is realpath-resolved (dangling symlinks are followed manually, loops
//!   are errors) and must still lie under an allowed root.
//!
//! JS exports mapped here: `allowedRoots` -> [`allowed_roots`],
//! `forBrowse` -> [`for_browse`], `forTarget` -> [`for_target`],
//! `forSaveFile` -> [`for_save_file`].  The `*_with_roots` variants take the
//! root list explicitly (the JS reads it from the environment on every
//! call) so tests do not have to mutate process-global env vars.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Result of an allowlist check, mirroring the JS `{ok, reason?, resolved?}`
/// objects (`resolved` is absent for [`for_save_file`], `reason` absent on
/// success).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowResult {
    /// Whether the path is allowed.
    pub ok: bool,
    /// Rejection reason (JS `reason`), `None` on success.
    pub reason: Option<String>,
    /// Lexically resolved absolute path (JS `resolved`); only set by the
    /// browse/target checks on success.
    pub resolved: Option<PathBuf>,
}

impl AllowResult {
    fn deny(reason: String) -> Self {
        Self {
            ok: false,
            reason: Some(reason),
            resolved: None,
        }
    }
}

/// `os.homedir()` equivalent: `$HOME` when set and non-empty, else the
/// real passwd home directory for the effective uid (Node's fallback when
/// `$HOME` is unset/empty; C1414 #7). Never fabricates `/home/$USER` or
/// `/tmp`; when no passwd entry exists the result is the empty path.
pub fn homedir() -> PathBuf {
    homedir_with_home(std::env::var("HOME").ok().as_deref())
}

/// Explicit-`$HOME` core for [`homedir`]: `Some(non-empty)` wins verbatim;
/// `None`/empty falls back to [`passwd_home`].
pub fn homedir_with_home(home: Option<&str>) -> PathBuf {
    match home {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => passwd_home(),
    }
}

/// Real home directory from the passwd entry (`getpwuid_r(getuid())`).
/// Thread-safe (caller-owned buffer); the buffer doubles on `ERANGE`
/// (bounded) and any failure yields the empty path.
#[cfg(unix)]
pub fn passwd_home() -> PathBuf {
    // SAFETY: getuid/getpwuid_r are thread-safe; `pwd` and `buf` are
    // caller-owned storage that outlives the call, and `result` is only
    // dereferenced when the call succeeded with a non-null entry. The
    // returned `pw_dir` points into `buf`, copied out before return.
    let uid = unsafe { libc::getuid() };
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf: Vec<libc::c_char> = vec![0; 1024];
    loop {
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() || pwd.pw_dir.is_null() {
                return PathBuf::new();
            }
            let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
            return PathBuf::from(dir.to_string_lossy().into_owned());
        }
        if rc == libc::ERANGE && buf.len() < 65_536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return PathBuf::new();
    }
}

/// Non-unix fallback: no passwd database to consult.
#[cfg(not(unix))]
pub fn passwd_home() -> PathBuf {
    PathBuf::new()
}

/// Lexical `path.resolve()`: relative paths are joined onto the current
/// directory, then `.`/`..` are folded lexically (no filesystem access, no
/// symlink resolution), matching Node's `resolve` for ordinary paths.
pub(crate) fn lexical_resolve(path: &Path) -> PathBuf {
    let joined: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

fn under(p: &Path, root: &Path) -> bool {
    // JS: `p === root || p.startsWith(root + '/')` — a plain string test, so
    // root `/` only ever matches itself. Preserved verbatim.
    let p = p.to_string_lossy();
    let root = root.to_string_lossy();
    p == root || p.starts_with(&format!("{root}/"))
}

/// Split an `INITIALIZER_ALLOWED_ROOTS` value exactly like the JS:
/// `value.split(':').filter(Boolean).map(resolve)`.
pub fn parse_allowed_roots_env(value: &str) -> Vec<PathBuf> {
    value
        .split(':')
        .filter(|r| !r.is_empty())
        .map(|r| lexical_resolve(Path::new(r)))
        .collect()
}

fn current_roots() -> Vec<PathBuf> {
    match std::env::var("INITIALIZER_ALLOWED_ROOTS") {
        Ok(v) if !v.is_empty() => parse_allowed_roots_env(&v),
        _ => vec![lexical_resolve(&homedir())],
    }
}

/// JS `allowedRoots()`.
pub fn allowed_roots() -> Vec<PathBuf> {
    current_roots()
}

fn relative_from(ancestor: &Path, abs: &Path) -> PathBuf {
    abs.strip_prefix(ancestor)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| abs.to_path_buf())
}

fn checked_real_path(abs_path: &Path, seen: &mut HashSet<PathBuf>) -> Result<PathBuf, String> {
    let abs = lexical_resolve(abs_path);
    let mut cur = abs.clone();
    loop {
        if cur.symlink_metadata().is_ok() {
            break;
        }
        let parent = lexical_resolve(&cur.join(".."));
        if parent == cur {
            break;
        }
        cur = parent;
    }
    let remainder = relative_from(&cur, &abs);
    match std::fs::canonicalize(&cur) {
        Ok(real_base) => {
            if remainder.as_os_str().is_empty() {
                Ok(real_base)
            } else {
                Ok(lexical_resolve(&real_base.join(&remainder)))
            }
        }
        Err(_) => {
            let is_link = cur
                .symlink_metadata()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if is_link {
                if seen.contains(&cur) {
                    return Err(format!("符号链接环：{}", cur.display()));
                }
                seen.insert(cur.clone());
                let target = std::fs::read_link(&cur).map_err(|e| e.to_string())?;
                let parent = cur.parent().map(Path::to_path_buf).unwrap_or_default();
                let dest = lexical_resolve(&parent.join(&target));
                let next = if remainder.as_os_str().is_empty() {
                    dest
                } else {
                    lexical_resolve(&dest.join(&remainder))
                };
                checked_real_path(&next, seen)
            } else {
                // Non-symlink whose realpath failed (race delete etc.): fall
                // back to the lexical path; the root check decides.
                Ok(abs)
            }
        }
    }
}

fn real_roots_of(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .map(|r| match std::fs::canonicalize(r) {
            Ok(v) => v,
            Err(_) => {
                let mut seen = HashSet::new();
                checked_real_path(r, &mut seen).unwrap_or_else(|_| r.clone())
            }
        })
        .collect()
}

struct OutsideCheck {
    outside: bool,
    real: PathBuf,
    real_roots: Vec<PathBuf>,
}

fn real_path_outside_roots(abs: &Path, roots: &[PathBuf]) -> OutsideCheck {
    let mut seen = HashSet::new();
    match checked_real_path(abs, &mut seen) {
        Err(_) => OutsideCheck {
            outside: true,
            real: abs.to_path_buf(),
            real_roots: Vec::new(),
        },
        Ok(real) => {
            let real_roots = real_roots_of(roots);
            let outside = !real_roots.iter().any(|r| under(&real, r));
            OutsideCheck {
                outside,
                real,
                real_roots,
            }
        }
    }
}

fn roots_join(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(":")
}

/// JS `forBrowse`, with an explicit root list.
pub fn for_browse_with_roots(p: &Path, roots: &[PathBuf]) -> AllowResult {
    let abs = lexical_resolve(p);
    if abs == Path::new("/") {
        return AllowResult::deny("拒绝根目录 /".to_string());
    }
    let hit = roots.iter().any(|r| under(&abs, r));
    if !hit {
        return AllowResult::deny(format!(
            "路径 {} 不在允许根 {} 之内",
            abs.display(),
            roots_join(roots)
        ));
    }
    let chk = real_path_outside_roots(&abs, roots);
    if chk.outside {
        return AllowResult::deny(format!(
            "真实路径 {} 逃出允许根（symlink 逃逸预检）",
            chk.real.display()
        ));
    }
    AllowResult {
        ok: true,
        reason: None,
        resolved: Some(abs),
    }
}

/// JS `forBrowse(p)` — roots from `INITIALIZER_ALLOWED_ROOTS` / `$HOME`.
pub fn for_browse(p: &Path) -> AllowResult {
    let roots = current_roots();
    for_browse_with_roots(p, &roots)
}

/// JS `forTarget`, with an explicit root list: strictly under a root, and
/// the nearest existing ancestor must be writable (`access(W_OK)`).
pub fn for_target_with_roots(p: &Path, roots: &[PathBuf]) -> AllowResult {
    let b = for_browse_with_roots(p, roots);
    if !b.ok {
        return b;
    }
    let resolved = b.resolved.clone().unwrap_or_default();
    if roots.contains(&resolved) {
        return AllowResult::deny("不允许把允许根本身当目标".to_string());
    }
    let chk = real_path_outside_roots(&resolved, roots);
    if chk.outside {
        return AllowResult::deny(format!(
            "真实路径 {} 逃出允许根（symlink 逃逸预检）",
            chk.real.display()
        ));
    }
    if chk.real_roots.contains(&chk.real) {
        return AllowResult::deny("不允许把允许根本身当目标".to_string());
    }
    let mut parent = resolved.clone();
    while !parent.exists() {
        let up = lexical_resolve(&parent.join(".."));
        if up == parent {
            break;
        }
        parent = up;
    }
    if !is_writable(&parent) {
        return AllowResult::deny(format!("父目录不可写：{}", parent.display()));
    }
    b
}

/// JS `forTarget(p)`.
pub fn for_target(p: &Path) -> AllowResult {
    let roots = current_roots();
    for_target_with_roots(p, &roots)
}

fn is_writable(dir: &Path) -> bool {
    // `fs.accessSync(parent, W_OK)` == libc access(2) with W_OK.
    use std::os::unix::ffi::OsStrExt;
    let c = match std::ffi::CString::new(dir.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return false,
    };
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// JS `forSaveFile`, with an explicit root list: an existing symlink target
/// is refused outright; otherwise the real-path root check applies.
pub fn for_save_file_with_roots(file: &Path, roots: &[PathBuf]) -> AllowResult {
    if let Ok(st) = file.symlink_metadata()
        && st.file_type().is_symlink() {
            return AllowResult::deny(format!(
                "目标是符号链接，拒绝写入：{}",
                file.display()
            ));
        }
    let chk = real_path_outside_roots(&lexical_resolve(file), roots);
    if chk.outside {
        return AllowResult::deny(format!(
            "真实路径 {} 逃出允许根（symlink 逃逸预检）",
            chk.real.display()
        ));
    }
    AllowResult {
        ok: true,
        reason: None,
        resolved: None,
    }
}

/// JS `forSaveFile(file)`.
pub fn for_save_file(file: &Path) -> AllowResult {
    let roots = current_roots();
    for_save_file_with_roots(file, &roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homedir_env_wins_and_passwd_fallback() {
        // Explicit non-empty $HOME wins verbatim (no passwd lookup).
        assert_eq!(
            homedir_with_home(Some("/tmp/example-home")),
            PathBuf::from("/tmp/example-home")
        );
        // Empty/unset $HOME falls back to the real passwd entry — never a
        // fabricated `/home/$USER` or `/tmp` path.
        assert_eq!(homedir_with_home(Some("")), passwd_home());
        assert_eq!(homedir_with_home(None), passwd_home());
        let fallback = passwd_home();
        assert!(
            fallback.as_os_str().is_empty() || fallback.is_absolute(),
            "passwd home must be empty or absolute: {fallback:?}"
        );
    }
}
