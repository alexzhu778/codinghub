//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/runtime.test.ts`.

use std::path::Path;

use ovis_agent_rules::capabilities::{herdr_capabilities, herdr_core_capabilities};
use ovis_herdr_adapter_core::{HcError, MachineExecResult, StopOptions};
use ovis_herdr_adapter_events::StubSocketProbe;
use ovis_herdr_core_proto::{CoreInfo, HelloInfo, Platform};
use ovis_herdr_env::discovery::FoundHc;
use ovis_herdr_runtime_misc::{
    EnvMap, HerdrCoreRuntime, RealRuntimeFs, RuntimeFs, RuntimeMiscError, TerminalEnvHcClient,
    HC_MOVED, RECOVERY_GAP_MS,
};
use serde_json::{json, Value};
use tempfile::TempDir;

fn stand_in() -> Result<Option<FoundHc>, RuntimeMiscError> {
    Ok(Some(FoundHc {
        bin: "/nonexistent/hc".into(),
        version: "0.1.17".into(),
        instead_of: None,
    }))
}

struct FakeCoreHc {
    pid: u64,
}

impl TerminalEnvHcClient for FakeCoreHc {
    fn hello(&self) -> Result<HelloInfo, HcError> {
        Ok(HelloInfo {
            version: "0.1.23".into(),
            core: CoreInfo {
                id: "core-1".into(),
                name: "pc".into(),
            },
            methods: vec![],
            features: vec![],
            logout_warning: None,
        })
    }

    fn server_status(&self) -> Result<Value, HcError> {
        Ok(json!({ "pid": self.pid, "holder": null, "holders": [] }))
    }

    fn machine_exec(
        &self,
        _argv: &[String],
        _timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError> {
        Ok(MachineExecResult::default())
    }

    fn server_restart(&self, _environment: &EnvMap) -> Result<Value, HcError> {
        Ok(json!({ "stopped": true }))
    }
}

struct MismatchedOwnerFs;

impl RuntimeFs for MismatchedOwnerFs {
    fn mkdir_700(&self, dir: &Path) -> Result<(), std::io::Error> {
        RealRuntimeFs.mkdir_700(dir)
    }

    fn ownership(&self, _dir: &Path) -> Result<Option<(u32, u32)>, std::io::Error> {
        Ok(Some((1000, 1001)))
    }

    fn chmod(&self, path: &Path, mode: u32) -> Result<(), std::io::Error> {
        RealRuntimeFs.chmod(path, mode)
    }

    fn exists(&self, path: &str) -> bool {
        RealRuntimeFs.exists(path)
    }
}

#[test]
fn refuses_unrelated_hc_in_ovis_hc_bin_and_runs_no_other() {
    let dir = TempDir::new().unwrap();
    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    env.insert("OVIS_HC_BIN".into(), "/fake/bin/hc".into());

    let probe = StubSocketProbe::new(false, false);
    let err = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &dir.path().join("state"),
            &mut env,
            Platform::Linux,
            None,
            |_| Ok(None),
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .err()
        .expect("should refuse");
    assert!(matches!(err, RuntimeMiscError::NoHerdrCore(_)));
    assert!(err.to_string().contains("OVIS_HC_BIN"));
}

#[test]
fn logs_warning_when_bundled_hc_falls_back_to_another_hc() {
    let dir = TempDir::new().unwrap();
    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    env.insert("OVIS_HC_BIN".into(), "/app/hc".into());
    env.insert("OVIS_HC_BIN_BUNDLED".into(), "1".into());

    let probe = StubSocketProbe::new(false, false);
    let mut started = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &dir.path().join("state"),
            &mut env,
            Platform::Linux,
            None,
            |_| {
                Ok(Some(FoundHc {
                    bin: "/usual/herdr-core".into(),
                    version: "0.1.17".into(),
                    instead_of: Some("/app/hc".into()),
                }))
            },
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .unwrap()
        .unwrap();

    assert_eq!(
        rt.hc_bin::<_, fn() -> Option<FoundHc>>(&env, 0, |_| true, None),
        "/usual/herdr-core"
    );
    assert_eq!(rt.warnings().len(), 1);
    assert!(rt.warnings()[0].contains("/app/hc"));
    assert!(rt.warnings()[0].contains("/usual/herdr-core"));
    rt.stop_runtime(&mut started, StopOptions::default());
}

#[test]
fn recovers_moved_hc_and_never_runs_unverified_file_at_old_path() {
    let dir = TempDir::new().unwrap();
    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());

    let probe = StubSocketProbe::new(false, false);
    let mut started = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &dir.path().join("state"),
            &mut env,
            Platform::Linux,
            None,
            |_| {
                Ok(Some(FoundHc {
                    bin: "/old/herdr-core".into(),
                    version: "0.1.17".into(),
                    instead_of: None,
                }))
            },
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .unwrap()
        .unwrap();

    // Old path disappears and recovery finds nothing -> returns HC_MOVED
    let bin = rt.hc_bin(&env, RECOVERY_GAP_MS, |_| false, Some(|| None));
    assert_eq!(bin, HC_MOVED);

    // Even if a file reappears at the old path, it is NOT handed out before a fresh search succeeds
    let bin_still_moved = rt.hc_bin(&env, RECOVERY_GAP_MS + 100, |_| true, Some(|| None));
    assert_eq!(bin_still_moved, HC_MOVED);

    // Once RECOVERY_GAP_MS elapses and recovery verifies a new binary, it is returned
    let recovered = rt.hc_bin(
        &env,
        RECOVERY_GAP_MS * 2,
        |_| false,
        Some(|| {
            Some(FoundHc {
                bin: "/new/herdr-core".into(),
                version: "0.1.18".into(),
                instead_of: None,
            })
        }),
    );
    assert_eq!(recovered, "/new/herdr-core");
    rt.stop_runtime(&mut started, StopOptions::default());
}

#[test]
fn drains_terminal_env_on_discovery_error_and_reports_refused_candidates() {
    let dir = TempDir::new().unwrap();
    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    let probe = StubSocketProbe::new(false, false);

    let mut read_called = false;
    let err = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &dir.path().join("state"),
            &mut env,
            Platform::Linux,
            None,
            |_| Err(RuntimeMiscError::Other("search failed".into())),
            || {
                read_called = true;
                Ok(EnvMap::new())
            },
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .err()
        .expect("should fail");
    assert!(err.to_string().contains("search failed"));
    assert!(read_called);
    assert!(!dir.path().join("state").exists());

    let err = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &dir.path().join("state"),
            &mut env,
            Platform::Linux,
            None,
            |on_refused| {
                on_refused("/open/herdr-core", "/open is writable by everyone");
                Ok(None)
            },
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .err()
        .expect("should fail");
    assert!(err
        .to_string()
        .contains("/open/herdr-core: /open is writable by everyone"));
    assert!(err.to_string().contains("OVIS_HC_BIN"));
}

#[test]
fn tightens_state_dir_mode_preserves_herdr_socket_before_and_passes_terminal_env() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    env.insert("HERDR_SOCKET".into(), "/old/herdr.sock".into());
    env.insert("HC_SOCKET".into(), "/run/hc.sock".into());
    env.insert("NO_COLOR".into(), "1".into());

    let mut term = EnvMap::new();
    term.insert("NO_COLOR".into(), String::new());
    term.insert("GH_TOKEN".into(), "from-profile".into());
    term.insert("HC_SOCKET".into(), "/elsewhere.sock".into());

    let probe = StubSocketProbe::new(false, false);
    let mut started = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &state,
            &mut env,
            Platform::Linux,
            None,
            |_| stand_in(),
            || Ok(term.clone()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .unwrap()
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert_eq!(
        env.get("HERDR_SOCKET").map(String::as_str),
        Some(started.socket_path())
    );
    assert_eq!(
        started.connect_env.get("HERDR_SOCKET").map(String::as_str),
        Some("/old/herdr.sock")
    );
    assert_eq!(
        started.connect_env.get("GH_TOKEN").map(String::as_str),
        Some("from-profile")
    );
    assert_eq!(
        started.connect_env.get("HC_SOCKET").map(String::as_str),
        Some("/run/hc.sock")
    );
    assert_eq!(
        started.connect_env.get("NO_COLOR").map(String::as_str),
        Some("")
    );

    rt.stop_runtime(&mut started, StopOptions::default());
}

#[test]
fn names_herdr_by_core_identity_and_changes_on_new_core_pid() {
    let dir = TempDir::new().unwrap();
    let probe = StubSocketProbe::new(false, false);

    let run_with_pid = |pid: u64| {
        let mut rt = HerdrCoreRuntime::new();
        let mut env = EnvMap::new();
        env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
        env.insert("HC_SOCKET".into(), "/run/hc.sock".into());
        let hc = FakeCoreHc { pid };
        let mut started = rt
            .start_runtime(
                &dir.path().join("state"),
                &mut env,
                Platform::Linux,
                None,
                |_| stand_in(),
                || Ok(EnvMap::new()),
                &probe,
                &probe,
                &RealRuntimeFs,
                Some(&hc),
                None,
            )
            .unwrap()
            .unwrap();
        let id = rt.core_identity(&env, Platform::Linux).cloned();
        // Changing HC_SOCKET later does not change fixed startup coreIdentity
        env.insert("HC_SOCKET".into(), "/run/elsewhere.sock".into());
        assert_eq!(rt.core_identity(&env, Platform::Linux).cloned(), id);
        rt.stop_runtime(&mut started, StopOptions::default());
        id
    };

    let first = run_with_pid(101).unwrap();
    let second = run_with_pid(101).unwrap();
    let third = run_with_pid(102).unwrap();
    assert_eq!(first, second);
    assert_ne!(first, third);
}

#[test]
fn refuses_another_users_state_directory_before_changing_its_mode() {
    let dir = TempDir::new().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    let probe = StubSocketProbe::new(false, false);

    let err = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            dir.path(),
            &mut env,
            Platform::Linux,
            None,
            |_| stand_in(),
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &MismatchedOwnerFs,
            None,
            None,
        )
        .err()
        .expect("should refuse");
    assert!(matches!(err, RuntimeMiscError::StateDirNotOwned));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}

#[test]
fn rejects_unsupported_os_and_alt_runtime_and_tracks_capabilities() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    let probe = StubSocketProbe::new(false, false);

    // Unsupported OS (freebsd)
    let mut rt = HerdrCoreRuntime::new();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    let err = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &state,
            &mut env,
            Platform::Linux,
            Some("freebsd"),
            |_| stand_in(),
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .err()
        .expect("freebsd rejected");
    assert!(err.to_string().contains("not freebsd"));
    assert!(!state.exists());
    assert_eq!(rt.capabilities(), herdr_capabilities());

    // alt-runtime
    let mut env_alt = EnvMap::new();
    env_alt.insert("OVIS_RUNTIME".into(), "alt-runtime".into());
    env_alt.insert("HERDR_SOCKET".into(), "default-socket".into());
    let err = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &state,
            &mut env_alt,
            Platform::Linux,
            None,
            |_| stand_in(),
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .err()
        .expect("alt-runtime rejected");
    assert!(matches!(err, RuntimeMiscError::NoAltRuntime(_)));
    assert_eq!(
        env_alt.get("HERDR_SOCKET").map(String::as_str),
        Some("default-socket")
    );

    // Default herdr leaves state/socket untouched even on Windows
    let mut env_default = EnvMap::new();
    env_default.insert("HERDR_SOCKET".into(), "default-socket".into());
    assert!(rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &state,
            &mut env_default,
            Platform::Win32,
            None,
            |_| stand_in(),
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .unwrap()
        .is_none());
    assert!(!state.exists());

    // herdr-core flips capabilities to HERDR_CORE and back to HERDR on stop
    let mut env_core = EnvMap::new();
    env_core.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    let mut started = rt
        .start_runtime::<_, _, _, _, FakeCoreHc>(
            &state,
            &mut env_core,
            Platform::Linux,
            None,
            |_| stand_in(),
            || Ok(EnvMap::new()),
            &probe,
            &probe,
            &RealRuntimeFs,
            None,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(rt.capabilities(), herdr_core_capabilities());
    rt.stop_runtime(&mut started, StopOptions::default());
    assert_eq!(rt.capabilities(), herdr_capabilities());
}
