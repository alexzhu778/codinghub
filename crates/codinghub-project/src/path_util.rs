//! Path and small shared helpers for [`crate::roster`], [`crate::test_guard`],
//! [`crate::system_prompts`] and [`crate::rotate_overlimit`].
//!
//! `homedir` / `lexical_resolve` are the utilities `roster.rs` previously
//! imported from `codinghub-scaffold`'s `allowlist` module; their semantics
//! are preserved verbatim (allowlist `homedir` = non-empty `$HOME`, else the
//! empty path — no passwd fallback; `lexical_resolve` = Node `path.resolve`
//! lexical normalisation). The remaining helpers are the minimal lifecycle
//! trait utilities the relocated `test_guard` / `system_prompts` modules
//! need (`normalize_path` / `resolve_absolute` / `js_len` / `now_ms` /
//! `random_hex`), copied 1:1 from `codinghub-lifecycle`'s `traits` module.
//!
//! Environment convention: functions taking an `env` map never read the
//! process environment; the no-map variants are thin shells that build the
//! map from the process environment (see [`crate::test_guard::process_env`]).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Explicit-env core for [`homedir`]: `env["HOME"]` when present and
/// non-empty (verbatim, untrimmed), else the empty path.
pub fn homedir_with_env(env: &HashMap<String, String>) -> PathBuf {
    match env.get("HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::new(),
    }
}

/// Thin shell delegating to [`homedir_with_env`] over the process
/// environment: `$HOME` when set and non-empty, else empty (the semantics
/// `roster` relied on via the scaffold allowlist `homedir`).
pub fn homedir() -> PathBuf {
    homedir_with_env(&crate::test_guard::process_env())
}

fn normalize_lexical(joined: &Path) -> PathBuf {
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

/// Explicit-cwd core for [`lexical_resolve`]: relative paths join `cwd`,
/// then `.`/`..` are folded lexically (no filesystem or symlink access).
pub fn lexical_resolve_with_cwd(path: &Path, cwd: &Path) -> PathBuf {
    let joined: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    normalize_lexical(&joined)
}

/// Thin shell delegating to [`lexical_resolve_with_cwd`] with the process
/// cwd (Node `path.resolve` semantics for ordinary paths).
pub fn lexical_resolve(path: &Path) -> PathBuf {
    match std::env::current_dir() {
        Ok(cwd) => lexical_resolve_with_cwd(path, &cwd),
        Err(_) => normalize_lexical(path),
    }
}

/// Lexical `.`/`..` normalisation keeping the root component (used on
/// already-absolute paths).
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    normalize_lexical(path)
}

/// Absolute-ise `path` like JS `resolve()` (relative paths join the
/// process cwd; `.`/`..` folded lexically; no symlink chasing).
pub(crate) fn resolve_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    normalize_path(&joined)
}

/// JS string `.length` (UTF-16 code units), as used by the legacy
/// length caps in `system-prompts.mjs`.
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Current wall-clock milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Lowercase hex string of `nibbles` random nibbles (xorshift seeded from
/// wall-clock nanos + pid + a process counter), for tmp-file/lock tokens.
pub(crate) fn random_hex(nibbles: usize) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ RANDOM_COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::SeqCst);
    let mut out = String::with_capacity(nibbles);
    while out.len() < nibbles {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push_str(&format!("{state:016x}"));
    }
    out.truncate(nibbles);
    out
}
