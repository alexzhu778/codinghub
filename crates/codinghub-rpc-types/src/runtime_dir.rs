//! Shared runtime-directory resolution for `codinghub-core`, `codinghub`, and `codinghub-webd` (Stage 234).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn env_nonempty<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty())
}

pub fn current_uid() -> u32 {
    #[cfg(unix)]
    { fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0) }
    #[cfg(not(unix))]
    { 0 }
}

#[cfg(unix)]
fn owned_writable_dir(path: &Path, uid: u32) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == uid && (m.permissions().mode() & 0o200) != 0)
}
#[cfg(not(unix))]
fn owned_writable_dir(_path: &Path, _uid: u32) -> bool { false }

pub fn has_usable_run_user_dir(uid: u32, run_user_base: &Path) -> bool {
    owned_writable_dir(&run_user_base.join(uid.to_string()), uid)
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let raw = raw.trim_start();
    let (q, body) = raw.strip_prefix('"').map(|r| ('"', r))
        .or_else(|| raw.strip_prefix('\'').map(|r| ('\'', r)))?;
    let (mut out, mut esc) = (String::new(), false);
    for ch in body.chars() {
        if q == '"' && esc {
            out.push(match ch { 'n' => '\n', 't' => '\t', 'r' => '\r', '"' => '"', '\\' => '\\', _ => return None });
            esc = false;
        } else if q == '"' && ch == '\\' { esc = true; }
        else if ch == q { return (!out.is_empty()).then_some(out); }
        else { out.push(ch); }
    }
    None
}

fn configured_socket(config_path: &Path) -> Option<String> {
    let meta = fs::metadata(config_path).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 { return None; }
    let text = fs::read_to_string(config_path).ok()?;
    let mut in_table = false;
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with('[') { in_table = true; continue; }
        if in_table { continue; }
        let Some((key, val)) = line.split_once('=') else { continue; };
        if key.trim().trim_matches(['"', '\'']) == "socket" {
            let parsed = parse_toml_string(val.trim());
            if parsed.is_some() { return parsed; }
        }
    }
    None
}

fn herdr_socket(env: &HashMap<String, String>) -> String {
    let home = env_nonempty(env, "HOME").unwrap_or("");
    let session = env_nonempty(env, "HC_SESSION").unwrap_or("default");
    let cfg_root = env_nonempty(env, "XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config"));
    if let Some(sock) = configured_socket(&cfg_root.join("herdr-core").join("config.toml")) {
        return sock;
    }
    let state_root = env_nonempty(env, "XDG_STATE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".local/state"));
    state_root.join("herdr-core").join(session).join(format!("{session}.sock"))
        .to_string_lossy().into_owned()
}

/// `${XDG_STATE_HOME:-$HOME/.local/state}/codinghub/run`.
pub fn default_fallback_runtime_dir(env: &HashMap<String, String>) -> PathBuf {
    let home = env_nonempty(env, "HOME").unwrap_or("");
    env_nonempty(env, "XDG_STATE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".local/state"))
        .join("codinghub").join("run")
}

pub fn default_herdr_socket(env: &HashMap<String, String>) -> PathBuf {
    PathBuf::from(herdr_socket(env))
}

fn prepare_fallback_dir(dir: &Path, uid: u32) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() { return Err(format!("运行目录不能是软链: {}", dir.display())); }
            if !meta.is_dir() { return Err(format!("运行目录不是目录: {}", dir.display())); }
            #[cfg(unix)]
            {
                if meta.uid() != uid { return Err(format!("运行目录属主不是当前用户: {}", dir.display())); }
                let mode = meta.permissions().mode() & 0o777;
                if (mode & 0o077) != 0 { return Err(format!("运行目录权限须为 0700（实际 {:04o}）: {}", mode, dir.display())); }
                if (mode & 0o200) == 0 { return Err(format!("运行目录不可写: {}", dir.display())); }
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|e| format!("创建运行目录失败 ({}): {e}", dir.display()))?;
            #[cfg(unix)]
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("设置运行目录权限失败 ({}): {e}", dir.display()))?;
            Ok(())
        }
        Err(e) => Err(format!("读取运行目录失败 ({}): {e}", dir.display())),
    }
}

/// Resolves (and prepares, when needed) the runtime directory, updating `env` with the same values
/// written to the process environment by [`init_runtime_dir_env`].
pub fn resolve_or_prepare_runtime_dir(
    env: &mut HashMap<String, String>, uid: u32, run_user_base: &Path,
) -> Result<PathBuf, String> {
    if let Some(xdg) = env_nonempty(env, "XDG_RUNTIME_DIR") { return Ok(PathBuf::from(xdg)); }
    let run_user = run_user_base.join(uid.to_string());
    if has_usable_run_user_dir(uid, run_user_base) { return Ok(run_user); }
    if env_nonempty(env, "HC_SOCKET").is_none() && env_nonempty(env, "HERDR_CORE_SOCKET").is_none() {
        let sock = default_herdr_socket(env).to_string_lossy().into_owned();
        env.insert("HC_SOCKET".into(), sock.clone());
        env.insert("HERDR_CORE_SOCKET".into(), sock);
    }
    let fallback = default_fallback_runtime_dir(env);
    prepare_fallback_dir(&fallback, uid)?;
    env.insert("XDG_RUNTIME_DIR".into(), fallback.to_string_lossy().into_owned());
    Ok(fallback)
}

/// Resolves the runtime directory from the process environment and applies any fallback values
/// to the process environment. Must run at the start of `main()` before any threads start.
pub fn init_runtime_dir_env() -> Result<(), String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    resolve_or_prepare_runtime_dir(&mut env, current_uid(), Path::new("/run/user"))?;
    for key in ["XDG_RUNTIME_DIR", "HC_SOCKET", "HERDR_CORE_SOCKET"] {
        if let Some(val) = env.get(key)
            && std::env::var(key).ok().as_deref() != Some(val.as_str())
        {
            // SAFETY: called at the very start of main() before any thread is spawned.
            unsafe { std::env::set_var(key, val); }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn env_with_home(home: &Path) -> HashMap<String, String> {
        HashMap::from([("HOME".into(), home.to_string_lossy().into_owned())])
    }

    #[test]
    fn fallback_without_xdg_or_run_user_sets_state_run_and_keeps_herdr_socket() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut env = env_with_home(&home);
        let got = resolve_or_prepare_runtime_dir(&mut env, current_uid(), &td.path().join("no-run")).unwrap();
        let expected = home.join(".local/state/codinghub/run");
        assert_eq!(got, expected);
        assert_eq!(env["XDG_RUNTIME_DIR"], expected.to_string_lossy());
        let herdr = home.join(".local/state/herdr-core/default/default.sock").to_string_lossy().into_owned();
        assert_eq!(env["HC_SOCKET"], herdr);
        assert_eq!(env["HERDR_CORE_SOCKET"], herdr);
        assert_eq!(fs::metadata(&expected).unwrap().permissions().mode() & 0o777, 0o700);
        // config.toml override must be honored before XDG_RUNTIME_DIR is rewritten
        let cfg_home = td.path().join("cfg-home");
        fs::create_dir_all(cfg_home.join(".config/herdr-core")).unwrap();
        fs::write(cfg_home.join(".config/herdr-core/config.toml"), "socket = \"/tmp/from-config.sock\"\n").unwrap();
        let mut cfg_env = env_with_home(&cfg_home);
        resolve_or_prepare_runtime_dir(&mut cfg_env, current_uid(), &td.path().join("no-run")).unwrap();
        assert_eq!(cfg_env["HC_SOCKET"], "/tmp/from-config.sock");
        assert_eq!(cfg_env["HERDR_CORE_SOCKET"], "/tmp/from-config.sock");
    }

    #[test]
    fn writable_run_user_and_existing_xdg_keep_behavior_unchanged() {
        let td = tempfile::tempdir().unwrap();
        let uid = current_uid();
        let base = td.path().join("run-user");
        let run_user = base.join(uid.to_string());
        fs::create_dir_all(&run_user).unwrap();
        fs::set_permissions(&run_user, fs::Permissions::from_mode(0o700)).unwrap();
        let home = td.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut env = env_with_home(&home);
        assert_eq!(resolve_or_prepare_runtime_dir(&mut env, uid, &base).unwrap(), run_user);
        assert_eq!(env.get("XDG_RUNTIME_DIR"), None);
        assert_eq!(env.get("HC_SOCKET"), None);
        assert_eq!(env.get("HERDR_CORE_SOCKET"), None);
        let mut xdg_env = env_with_home(&home);
        xdg_env.insert("XDG_RUNTIME_DIR".into(), "/tmp/keep-xdg".into());
        assert_eq!(resolve_or_prepare_runtime_dir(&mut xdg_env, uid, &base).unwrap(), PathBuf::from("/tmp/keep-xdg"));
        assert_eq!(xdg_env.get("HC_SOCKET"), None);
        assert_eq!(xdg_env["XDG_RUNTIME_DIR"], "/tmp/keep-xdg");
    }

    #[test]
    fn existing_fallback_rejects_loose_mode_wrong_owner_and_symlink() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let fallback = home.join(".local/state/codinghub/run");
        fs::create_dir_all(&fallback).unwrap();
        let uid = current_uid();
        for mode in [0o755, 0o777] {
            fs::set_permissions(&fallback, fs::Permissions::from_mode(mode)).unwrap();
            let mut env = env_with_home(&home);
            let err = resolve_or_prepare_runtime_dir(&mut env, uid, &td.path().join("no-run")).unwrap_err();
            assert!(err.contains("0700") || err.contains("权限"), "{err}");
        }
        fs::set_permissions(&fallback, fs::Permissions::from_mode(0o700)).unwrap();
        let mut env = env_with_home(&home);
        let err = resolve_or_prepare_runtime_dir(&mut env, uid.wrapping_add(1), &td.path().join("no-run")).unwrap_err();
        assert!(err.contains("属主"), "{err}");
        let link_home = td.path().join("link-home");
        let link_dir = link_home.join(".local/state/codinghub");
        fs::create_dir_all(&link_dir).unwrap();
        let real = td.path().join("real-run");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, link_dir.join("run")).unwrap();
        let mut env = env_with_home(&link_home);
        let err = resolve_or_prepare_runtime_dir(&mut env, uid, &td.path().join("no-run")).unwrap_err();
        assert!(err.contains("软链"), "{err}");
    }
}
