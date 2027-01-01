//! Isolated test-only no-auth startup gates (compiled ONLY with `--features test-no-auth`).
#![allow(dead_code)]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

const REQUIRED_ISOLATED_VARS: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "CODINGHUB_AUTH_FILE",
    "CODINGHUB_DEVICES_FILE",
    "CODINGHUB_PROJECTS_FILE",
];
const REQUIRED_SOCKET_VARS: &[&str] = &["HERDR_CORE_SOCKET", "HC_SOCKET", "CODINGHUB_CORE_SOCK"];
const MARKER_FILE: &str = ".iso-portal-owned";

fn current_real_uid() -> Result<u32, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self")
            .map(|m| m.uid())
            .map_err(|e| format!("failed to read /proc/self uid: {e}"))
    }
    #[cfg(not(unix))]
    Err("test-no-auth is only supported on unix".into())
}

fn read_os_real_home(uid: u32) -> Result<PathBuf, String> {
    let passwd = std::fs::read_to_string("/etc/passwd")
        .map_err(|e| format!("failed to read /etc/passwd: {e}"))?;
    for line in passwd.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let (_name, _pw, f_uid, _gid, _gecos, f_home) = match (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) {
            (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) => (a, b, c, d, e, f),
            _ => continue,
        };
        if f_uid.parse::<u32>().ok() == Some(uid) && !f_home.is_empty() {
            return Ok(canonicalize_best_effort(Path::new(f_home)));
        }
    }
    Err(format!("uid {uid} not found in /etc/passwd"))
}

fn canonicalize_best_effort(raw: &Path) -> PathBuf {
    let mut existing = raw.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                tail.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut out = std::fs::canonicalize(&existing).unwrap_or(existing);
    for seg in tail.into_iter().rev() {
        if seg != "." && seg != ".." {
            out.push(seg);
        }
    }
    out
}

fn find_iso_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(MARKER_FILE).is_file() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn is_forbidden_real_path(p: &Path, real_home: &Path) -> Option<&'static str> {
    let exact_or_under = [
        (real_home.join(".config/codinghub"), "real_home/.config/codinghub"),
        (real_home.join(".local/share/codinghub"), "real_home/.local/share/codinghub"),
        (real_home.join(".config/ovis"), "real_home/.config/ovis"),
    ];
    for (dir, label) in exact_or_under {
        if p == dir || p.starts_with(&dir) {
            return Some(label);
        }
    }
    let state_prefix = real_home.join(".local/state/codinghub").to_string_lossy().into_owned();
    let p_str = p.to_string_lossy();
    if p_str.starts_with(&state_prefix) {
        return Some("real_home/.local/state/codinghub*");
    }
    if p.components().any(|c| matches!(c, Component::Normal(s) if s == "ledger" || s == "work")) {
        return Some("ledger/ or work/");
    }
    None
}
fn validate_listen(listen_addr: SocketAddr) -> Result<(), String> {
    if !listen_addr.ip().is_loopback() {
        return Err(format!("gate1: listen ip must be loopback, got {}", listen_addr.ip()));
    }
    let port = listen_addr.port();
    if !(17300..=17999).contains(&port) {
        return Err(format!("gate2: listen port must be in 17300..=17999, got {port}"));
    }
    Ok(())
}
fn validate_iso_dir(dir: &Path, real_home: &Path, uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !dir.is_absolute() { return Err(format!("iso dir must be absolute: {}", dir.display())); }
    if dir.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) { return Err(format!("iso dir must not contain '.' or '..': {}", dir.display())); }
    let fname = dir.file_name().and_then(|s| s.to_str()).ok_or_else(|| format!("bad iso dir name: {}", dir.display()))?;
    let name = fname.strip_prefix("iso-portal-").ok_or_else(|| format!("iso dir name must be iso-portal-<name>: {fname}"))?;
    if name.is_empty() || name.len() > 16 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return Err(format!("invalid iso-portal name: {name:?} (need 1..=16 of [A-Za-z0-9_-])")); }
    if dir.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) != Some("tmp") { return Err(format!("iso dir parent must be tmp: {}", dir.display())); }
    let mut cur = PathBuf::from("/");
    for comp in dir.components().skip(1) {
        cur.push(comp.as_os_str());
        let meta = std::fs::symlink_metadata(&cur).map_err(|e| format!("iso component {}: {e}", cur.display()))?;
        if meta.file_type().is_symlink() { return Err(format!("iso dir path contains symlink component: {}", cur.display())); }
    }
    let canon = std::fs::canonicalize(dir).map_err(|e| format!("cannot canonicalize iso dir {}: {e}", dir.display()))?;
    if canon != dir { return Err(format!("iso dir canonical path differs: {} != {}", canon.display(), dir.display())); }
    let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !meta.is_dir() || meta.uid() != uid || (meta.mode() & 0o777) != 0o700 { return Err(format!("iso dir must be uid-owned dir mode 0700 (uid={} mode={:o})", meta.uid(), meta.mode() & 0o777)); }
    let marker = dir.join(MARKER_FILE);
    let mm = std::fs::symlink_metadata(&marker).map_err(|e| format!("missing marker {}: {e}", marker.display()))?;
    if mm.file_type().is_symlink() || !mm.file_type().is_file() || mm.uid() != uid { return Err(format!("marker must be uid-owned regular non-symlink file: {}", marker.display())); }
    if let Some(hit) = is_forbidden_real_path(dir, real_home) { return Err(format!("iso dir hits forbidden real path {hit}: {}", dir.display())); }
    Ok(())
}
pub fn build_isolated_env(inherited: &HashMap<String, String>, iso: &Path, listen_addr: SocketAddr) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for key in ["PATH", "LANG", "TZ"] { if let Some(v) = inherited.get(key) { out.insert(key.to_string(), v.clone()); } }
    let p = |rel: &str| iso.join(rel).to_string_lossy().into_owned();
    out.insert("INITIALIZER_HOST".into(), listen_addr.ip().to_string());
    out.insert("INITIALIZER_PORT".into(), listen_addr.port().to_string());
    for (k, rel) in [
        ("HOME", "home"), ("XDG_CONFIG_HOME", "cfg"), ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "rt"),
        ("CODINGHUB_AUTH_FILE", "cfg/auth.json"), ("CODINGHUB_DEVICES_FILE", "cfg/devices.json"), ("CODINGHUB_PROJECTS_FILE", "cfg/projects.json"),
        ("CODINGHUB_WORKSPACES_FILE", "cfg/workspaces.json"), ("CODINGHUB_PLUGINS_DIR", "cfg/plugins"), ("CODINGHUB_OVIS_ENV_FILE", "cfg/ovis.env"),
        ("OVIS_ENV_FILE", "cfg/ovis.env"), ("OVIS_DEVICES_FILE", "cfg/ovis-devices.json"), ("HERDR_CORE_SOCKET", "rt/herdr.sock"), ("HC_SOCKET", "rt/herdr.sock"),
        ("HERDR_CONFIG_PATH", "cfg/herdr.toml"), ("HERDR_PLUGIN_CONFIG_DIR", "cfg/herdr-plugins"), ("CODINGHUB_CORE_SOCK", "rt/core.sock"),
        ("CODINGHUB_CORE_SOCKET", "rt/core.sock"), ("CODINGHUB_OVISD_SOCKET", "rt/ovisd.sock"), ("OVISD_UNIX_SOCKET", "rt/ovisd.sock"),
        ("CODINGHUB_OVISD_STATE_DIR", "state/ovisd"), ("AGENT_PANEL_DATA_DIR", "data/agent-panel"), ("AGENT_PANEL_UNIX_SOCKET", "rt/agent-panel.sock"),
        ("CODINGHUB_AGENT_PANEL_SOCKET", "rt/agent-panel.sock"), ("CODINGHUB_PANEL_SOCKET", "rt/agent-panel.sock"),
    ] { out.insert(k.into(), p(rel)); }
    out.insert("OVIS_URL".into(), "http://127.0.0.1:1".into());
    out
}
pub fn prepare_or_exit(dir_arg: &str, listen_addr: SocketAddr) {
    let build = || -> Result<HashMap<String, String>, String> {
        let uid = current_real_uid()?;
        let real_home = read_os_real_home(uid)?;
        validate_listen(listen_addr)?;
        let dir = PathBuf::from(dir_arg);
        validate_iso_dir(&dir, &real_home, uid)?;
        Ok(build_isolated_env(&std::env::vars().collect(), &dir, listen_addr))
    };
    let env = match build() {
        Ok(env) => env,
        Err(reason) => { eprintln!("[test-no-auth] isolation check failed: {reason}"); std::process::exit(2); }
    };
    let old: Vec<std::ffi::OsString> = std::env::vars_os().map(|(k, _)| k).collect();
    // SAFETY: main() calls this before the Tokio runtime spawns any thread.
    for k in old { unsafe { std::env::remove_var(&k); } }
    for (k, v) in &env { unsafe { std::env::set_var(k, v); } }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_rpc::resolve_core_socket;
    use std::os::unix::fs::{PermissionsExt, symlink};
    fn make_iso(base: &Path, rel: &str) -> PathBuf {
        let dir = base.join(rel); std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.join(MARKER_FILE), "owned\n").unwrap(); dir
    }
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let td = tempfile::tempdir().unwrap(); let base = std::fs::canonicalize(td.path()).unwrap();
        std::fs::create_dir_all(base.join("tmp")).unwrap(); std::fs::create_dir_all(base.join("real/.config/codinghub")).unwrap();
        std::fs::write(base.join("real/.config/codinghub/auth.json"), "{}\n").unwrap(); std::fs::write(base.join("real/core.sock"), "").unwrap();
        let iso = make_iso(&base, "tmp/iso-portal-ok"); (td, iso, base.join("real"))
    }
    #[test]
    fn rejects_bad_listen_ip_and_port() {
        assert!(validate_listen("127.0.0.1:17320".parse().unwrap()).is_ok());
        for a in ["0.0.0.0:17320", "192.168.1.5:17320"] { assert!(validate_listen(a.parse().unwrap()).unwrap_err().contains("gate1")); }
        for a in ["127.0.0.1:7320", "127.0.0.1:17299", "127.0.0.1:18000"] { assert!(validate_listen(a.parse().unwrap()).unwrap_err().contains("gate2")); }
    }
    #[test]
    fn rejects_bad_iso_dir_names_mode_marker_and_symlinks() {
        let (td, iso, real) = fixture();
        let base = std::fs::canonicalize(td.path()).unwrap(); let uid = current_real_uid().unwrap();
        assert!(validate_iso_dir(&iso, &real, uid).is_ok());
        let err = |d: &Path| validate_iso_dir(d, &real, uid).unwrap_err();
        for (rel, needle) in [("tmp/not-iso", "iso-portal-<name>"), ("tmp/iso-portal-abcdefghijklmnopq", "invalid iso-portal name"), ("tmp/iso-portal-bad.name", "invalid iso-portal name"), ("other/iso-portal-ok", "parent must be tmp")] {
            assert!(err(&make_iso(&base, rel)).contains(needle), "{rel}");
        }
        let mode = make_iso(&base, "tmp/iso-portal-mode"); std::fs::set_permissions(&mode, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err(&mode).contains("0700"));
        let nomark = make_iso(&base, "tmp/iso-portal-nomark"); std::fs::remove_file(nomark.join(MARKER_FILE)).unwrap();
        assert!(err(&nomark).contains("missing marker"));
        let sm = make_iso(&base, "tmp/iso-portal-symmark"); std::fs::remove_file(sm.join(MARKER_FILE)).unwrap();
        symlink(base.join("real/.config/codinghub/auth.json"), sm.join(MARKER_FILE)).unwrap(); assert!(err(&sm).contains("non-symlink"));
        let real_tmp = base.join("sym/real/tmp"); std::fs::create_dir_all(&real_tmp).unwrap();
        make_iso(&base, "sym/real/tmp/iso-portal-ok"); std::fs::create_dir_all(base.join("sym/plain")).unwrap();
        symlink(&real_tmp, base.join("sym/plain/tmp")).unwrap(); assert!(err(&base.join("sym/plain/tmp/iso-portal-ok")).contains("symlink"));
        assert!(err(&make_iso(&base, "work/tmp/iso-portal-ok")).contains("forbidden"));
    }
    #[test]
    fn repro_r1_gate1_dotdot_auth_path_rejected_and_recomputed() {
        let (td, iso, real) = fixture();
        let base = std::fs::canonicalize(td.path()).unwrap(); let uid = current_real_uid().unwrap();
        let weird = format!("{}/cfg/missing/../../../../{}/.config/codinghub/auth.json", iso.display(), real.display());
        assert!(validate_iso_dir(Path::new(&weird), &real, uid).unwrap_err().contains("'..'"));
        let inherited = HashMap::from([
            ("PATH".to_string(), "/usr/bin:/bin".to_string()), ("LANG".to_string(), "C.UTF-8".to_string()),
            ("CODINGHUB_AUTH_FILE".to_string(), weird.clone()), ("CODINGHUB_DEVICES_FILE".to_string(), format!("{}/devices.json", real.display())),
            ("SOME_SECRET".to_string(), "must-not-survive".to_string()),
        ]);
        let iso = base.join("tmp/iso-portal-ok");
        let d = build_isolated_env(&inherited, &iso, "127.0.0.1:17320".parse().unwrap());
        assert_eq!(d["CODINGHUB_AUTH_FILE"], iso.join("cfg/auth.json").to_string_lossy());
        assert_eq!(d["CODINGHUB_DEVICES_FILE"], iso.join("cfg/devices.json").to_string_lossy());
        assert!(!d.values().any(|v| v.contains(&real.to_string_lossy().into_owned()) || v.contains("..")));
        assert!(!d.contains_key("SOME_SECRET") && d["PATH"] == "/usr/bin:/bin" && d["LANG"] == "C.UTF-8");
    }
    #[test]
    fn repro_r1_gate2_inherited_overrides_cleared_and_derived() {
        let (_td, iso, real) = fixture(); let iso = std::fs::canonicalize(iso).unwrap();
        let addr: SocketAddr = "127.0.0.1:17320".parse().unwrap();
        let inherited = HashMap::from([
            ("PATH".to_string(), "/usr/bin:/bin".to_string()), ("LANG".to_string(), "C.UTF-8".to_string()), ("TZ".to_string(), "UTC".to_string()),
            ("CODINGHUB_CORE_SOCKET".to_string(), format!("{}/core.sock", real.display())), ("CODINGHUB_CORE_SOCK".to_string(), format!("{}/core.sock", real.display())),
            ("OVIS_URL".to_string(), "http://127.0.0.1:7317".to_string()), ("AGENT_PANEL_DATA_DIR".to_string(), format!("{}/ap", real.display())),
            ("HERDR_CORE_SOCKET".to_string(), "http://example.invalid/x".to_string()), ("CODINGHUB_OVISD_SOCKET".to_string(), "/tmp/codinghub-ovisd-1000/x.sock".to_string()),
        ]);
        let d = build_isolated_env(&inherited, &iso, addr); let s = iso.to_string_lossy().into_owned();
        assert_eq!(d["CODINGHUB_CORE_SOCKET"], format!("{s}/rt/core.sock")); assert_eq!(d["CODINGHUB_CORE_SOCK"], format!("{s}/rt/core.sock"));
        assert_eq!(d["OVIS_URL"], "http://127.0.0.1:1"); assert_eq!(d["AGENT_PANEL_DATA_DIR"], format!("{s}/data/agent-panel"));
        assert_eq!(d["HERDR_CORE_SOCKET"], format!("{s}/rt/herdr.sock")); assert_eq!(d["CODINGHUB_OVISD_SOCKET"], format!("{s}/rt/ovisd.sock"));
        assert!(!d.values().any(|v| v.contains(&real.to_string_lossy().into_owned())));
        assert_eq!(d["PATH"], "/usr/bin:/bin"); assert_eq!(d["LANG"], "C.UTF-8"); assert_eq!(d["TZ"], "UTC");
        assert_eq!(resolve_core_socket(&d), iso.join("rt/core.sock")); assert_eq!(d.len(), 3 + 29);
    }
}
