//! Stage 207 (I-632): hc socket + XDG_RUNTIME_DIR forwarding tests.

use codinghub_mail::hc;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved_hc: Option<OsString>,
    saved_xdg: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            saved_hc: std::env::var_os("HC_SOCKET"),
            saved_xdg: std::env::var_os("XDG_RUNTIME_DIR"),
            _lock: lock,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        restore("HC_SOCKET", self.saved_hc.take());
        restore("XDG_RUNTIME_DIR", self.saved_xdg.take());
    }
}

fn restore(key: &str, val: Option<OsString>) {
    // SAFETY: callers hold ENV_LOCK for the whole mutation window.
    unsafe {
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}

fn fake_hc(dir: &Path) -> PathBuf {
    let path = dir.join("hc-stage207");
    let script = r#"#!/bin/sh
if [ "${CH_MOCK_DEPTH:-0}" -ge 8 ]; then echo CH_MOCK_DEPTH_LOOP >&2; exit 91; fi
printf 'HC_SOCKET=%s\n' "${HC_SOCKET-__UNSET__}"
printf 'XDG_RUNTIME_DIR=%s\n' "${XDG_RUNTIME_DIR-__UNSET__}"
"#;
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn stage207_hc_socket_and_xdg_runtime_dir_forwarded() {
    let _guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_hc(dir.path());
    // SAFETY: serialized by EnvGuard's ENV_LOCK.
    unsafe {
        std::env::set_var("HC_SOCKET", "/tmp/stage207/custom.sock");
        std::env::set_var("XDG_RUNTIME_DIR", "/tmp/stage207-xdg");
    }
    let r = hc::hc_with_bin(Some(&bin), &["ls".to_string()], 5_000);
    assert_eq!(r.status, 0, "{r:?}");
    assert!(r.out.contains("HC_SOCKET=/tmp/stage207/custom.sock"), "{}", r.out);
    assert!(r.out.contains("XDG_RUNTIME_DIR=/tmp/stage207-xdg"), "{}", r.out);
    assert_eq!(hc::core_sock(), PathBuf::from("/tmp/stage207/custom.sock"));
    let env = |k: &str| match k {
        "XDG_RUNTIME_DIR" => Some("/tmp/stage207-xdg".to_string()),
        _ => None,
    };
    assert_eq!(
        hc::core_sock_with(&env),
        PathBuf::from("/tmp/stage207-xdg/herdr-core/default.sock")
    );
}

#[test]
fn stage207_hc_socket_unset_uses_clean_env_fallback() {
    let _guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_hc(dir.path());
    // SAFETY: serialized by EnvGuard's ENV_LOCK.
    unsafe {
        std::env::remove_var("HC_SOCKET");
        std::env::remove_var("XDG_RUNTIME_DIR");
    }
    let r = hc::hc_with_bin(Some(&bin), &["ls".to_string()], 5_000);
    assert_eq!(r.status, 0, "{r:?}");
    let fallback = format!("/run/user/{}", unsafe { libc::getuid() });
    assert!(r.out.contains("HC_SOCKET=__UNSET__"), "{}", r.out);
    assert!(r.out.contains(&format!("XDG_RUNTIME_DIR={fallback}")), "{}", r.out);
    assert_eq!(
        hc::core_sock(),
        PathBuf::from(&fallback).join("herdr-core").join("default.sock")
    );
}
