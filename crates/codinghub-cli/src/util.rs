//! Small std-only helpers shared across the CLI modules.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Environment lookup returning `None` for missing or empty values.
pub fn env_nonempty<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key).map(|s| s.trim_end()).filter(|s| !s.is_empty())
}

/// Home directory from `HOME`, falling back to the passwd entry for the
/// current uid (mirrors the Node `os.homedir()` behaviour closely enough).
pub fn home_dir(env: &HashMap<String, String>) -> PathBuf {
    if let Some(home) = env_nonempty(env, "HOME") {
        return PathBuf::from(home);
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if let Ok(passwd) = fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 6 && parts[2] == uid.to_string() && !parts[5].is_empty() {
                return PathBuf::from(parts[5]);
            }
        }
    }
    PathBuf::from(format!("/home/{uid}"))
}

/// Current uid via `getuid`.
pub fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// Millisecond epoch timestamp.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// ISO-8601 UTC timestamp with millisecond precision (`2026-01-01T00:00:00.000Z`).
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Lexically absolutize `path` against `cwd` (no filesystem access):
/// `.` segments are dropped and `..` segments pop one component.
pub fn absolutize(cwd: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
            Component::Prefix(p) => out.push(p.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Fills `buf` from the OS CSPRNG (`getrandom`). Fails closed if the OS
/// CSPRNG is unavailable — never falls back to time/pid PRNG (`C1414` #3).
pub fn random_bytes(buf: &mut [u8]) {
    getrandom::fill(buf).expect("OS CSPRNG (getrandom) failed; refusing insecure fallback");
}

/// Lowercase hex encoding.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Hex decoding; odd lengths and non-hex characters decode to failure.
pub fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

/// Random lowercase hex string of `n_bytes` entropy bytes.
pub fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    random_bytes(&mut buf);
    hex_encode(&buf)
}

/// Parses a leading integer in the spirit of JS `parseInt` (optional sign,
/// digit prefix); returns `None` when no digit prefix exists.
pub fn parse_int_prefix(raw: &str) -> Option<i64> {
    let text = raw.trim();
    let mut end = 0usize;
    let chars: Vec<char> = text.chars().collect();
    if end < chars.len() && (chars[end] == '-' || chars[end] == '+') {
        end += 1;
    }
    let digits_start = end;
    while end < chars.len() && chars[end].is_ascii_digit() {
        end += 1;
    }
    if end == digits_start {
        return None;
    }
    text[..text.char_indices().nth(end).map_or(text.len(), |(idx, _)| idx)]
        .parse::<i64>()
        .ok()
}

/// Strict positive-integer parse (whole trimmed string, `> 0`, no leading zeros
/// — matching JS `String(parseInt(v)) === v.trim()`, `C1414` #11).
pub fn parse_positive_strict(raw: &str) -> Option<u64> {
    let text = raw.trim();
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match text.parse::<u64>() {
        Ok(v) if v > 0 => Some(v),
        _ => None,
    }
}

/// Writes `contents` to `path` via a `0600` temp file in the same directory
/// followed by an atomic rename. The parent directory is created `0700`
/// when it does not yet exist (auth store behaviour); pass
/// `parent_mode_0700 = false` to leave a pre-existing parent untouched
/// (it is never chmodded either way when it already existed).
pub fn write_atomic_0600(path: &Path, contents: &str, parent_mode_0700: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
            if parent_mode_0700 {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let file_name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(".{file_name}.tmp-{}-{}-{}", std::process::id(), now_ms(), random_hex(3)));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(contents.as_bytes())?;
        drop(file);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, path)?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Expands a leading `~` or `~/` against `home`.
pub fn expand_home(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path)
    }
}

/// Infers project root from `CODINGHUB_PROJECT_ROOT` (absolutized against `cwd`)
/// or the nearest ancestor of `cwd` containing `ledger/roster.md`.
pub fn infer_project_root(env: &HashMap<String, String>, cwd: &Path) -> Option<String> {
    if let Some(raw) = env_nonempty(env, "CODINGHUB_PROJECT_ROOT") {
        return Some(absolutize(cwd, Path::new(raw)).to_string_lossy().into_owned());
    }
    for dir in cwd.ancestors() {
        if dir.join("ledger").join("roster.md").is_file() {
            return Some(dir.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ch-s203-infer-{}", std::process::id())).join(tag);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn infer_root_env_wins_and_absolutizes() {
        let dir = tmp_dir("env");
        let mut env = HashMap::new();
        env.insert("CODINGHUB_PROJECT_ROOT".to_string(), "rel/proj".to_string());
        assert_eq!(infer_project_root(&env, &dir), Some(dir.join("rel/proj").to_string_lossy().into_owned()));
        assert_eq!(infer_project_root(&env, Path::new("/a/b")), Some("/a/b/rel/proj".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn infer_root_walks_ancestors() {
        let dir = tmp_dir("anc");
        let sub = dir.join("a/b");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(dir.join("ledger")).unwrap();
        fs::write(dir.join("ledger/roster.md"), "# r\n").unwrap();
        assert_eq!(infer_project_root(&HashMap::new(), &sub), Some(dir.to_string_lossy().into_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn infer_root_none_without_roster() {
        let dir = tmp_dir("none");
        assert_eq!(infer_project_root(&HashMap::new(), &dir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_kickoff_infers_root_and_explicit_flag_wins() {
        let dir = tmp_dir("parse");
        let sub = dir.join("sub/dir");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(dir.join("ledger")).unwrap();
        fs::write(dir.join("ledger").join("roster.md"), "# r\n").unwrap();
        let ctx = crate::parse::Ctx { env: HashMap::new(), cwd: sub.clone(), lang: "en".to_string() };
        let args = |extra: &[&str]| {
            let mut v: Vec<String> = ["subcli", "kickoff", "--stage", "203", "--to", "supervisor"].iter().map(|s| s.to_string()).collect();
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        if let crate::parse::Action::Rpc(rpc) = crate::parse::parse_cli(&ctx, &args(&[])) {
            assert_eq!(rpc.params["projectRoot"], serde_json::json!(dir.to_string_lossy()));
        } else {
            panic!("expected Rpc action");
        }
        if let crate::parse::Action::Rpc(rpc) = crate::parse::parse_cli(&ctx, &args(&["--project-root", "other"])) {
            assert_eq!(rpc.params["projectRoot"], serde_json::json!(sub.join("other").to_string_lossy()));
        } else {
            panic!("expected Rpc action");
        }
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn parse_worktrees_dir_skips_inferred_root() {
        let (pa, pb) = (tmp_dir("wta"), tmp_dir("wtb"));
        let (sa, sb) = (pa.to_string_lossy().into_owned(), pb.to_string_lossy().into_owned());
        let ctx = crate::parse::Ctx { env: HashMap::from([("CODINGHUB_PROJECT_ROOT".to_string(), sa.clone())]), cwd: pa.join("sub"), lang: "en".to_string() };
        fs::create_dir_all(&ctx.cwd).unwrap();
        let params = |extra: &[&str]| {
            let mut v: Vec<String> = ["subcli", "worktrees"].iter().map(|s| s.to_string()).collect();
            v.extend(extra.iter().map(|s| s.to_string()));
            match crate::parse::parse_cli(&ctx, &v) { crate::parse::Action::Rpc(r) => r.params, other => panic!("expected Rpc, got {other:?}") }
        };
        let (ja, jb) = (serde_json::json!(sa), serde_json::json!(sb));
        let p = params(&["--dir", &sb]);
        assert!(p["projectRoot"].is_null() && p["dir"] == jb);
        let p = params(&["--project-root", &sa, "--dir", &sb]);
        assert!(p["projectRoot"] == ja && p["dir"] == jb);
        assert_eq!(params(&[])["projectRoot"], ja);
        let _ = (fs::remove_dir_all(&pa), fs::remove_dir_all(&pb));
    }
}
