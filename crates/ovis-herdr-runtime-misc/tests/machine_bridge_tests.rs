//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/machine-bridge.ts` unit tests.

use indexmap::IndexMap;
use ovis_herdr_adapter_core::HcError;
use ovis_herdr_core_proto::{LogoutWarning, Platform};
use ovis_herdr_runtime_misc::{
    build_machine_bridge_command, build_machine_bridge_env, list_hc_machines, parse_hc_machines,
    start_machine_bridge, HcMachine, MachineBridgeLaunchSpec, MachineBridgeLauncher,
    MachineBridgeSpawnOutcome, MachineListClient, RuntimeMiscError,
};
use serde_json::{json, Value};
use tempfile::TempDir;

struct FakeMachineList {
    payload: Value,
}

impl MachineListClient for FakeMachineList {
    fn machine_list(&self) -> Result<Value, HcError> {
        Ok(self.payload.clone())
    }
}

struct FakeLauncher {
    outcome: MachineBridgeSpawnOutcome,
    last_spec: Option<MachineBridgeLaunchSpec>,
    force_killed: usize,
    stopped: usize,
}

impl FakeLauncher {
    fn new(outcome: MachineBridgeSpawnOutcome) -> Self {
        Self {
            outcome,
            last_spec: None,
            force_killed: 0,
            stopped: 0,
        }
    }
}

impl MachineBridgeLauncher for FakeLauncher {
    fn spawn(
        &mut self,
        spec: &MachineBridgeLaunchSpec,
    ) -> Result<MachineBridgeSpawnOutcome, RuntimeMiscError> {
        self.last_spec = Some(spec.clone());
        Ok(self.outcome.clone())
    }

    fn stop(&mut self) -> Result<(), RuntimeMiscError> {
        self.stopped += 1;
        Ok(())
    }

    fn force_kill(&mut self) -> Result<(), RuntimeMiscError> {
        self.force_killed += 1;
        Ok(())
    }
}

#[test]
fn list_hc_machines_filters_temporary_and_attaches_logout_warning_for_0_1_21_plus() {
    let client = FakeMachineList {
        payload: json!({
            "machines": [
                {
                    "id": "m1",
                    "name": "lab",
                    "state": "connected",
                    "version": "0.1.21",
                    "keeps_running_after_logout": false,
                    "logout_linger_user": "alice"
                },
                {
                    "id": "m2",
                    "name": "old-box",
                    "state": "connected",
                    "version": "0.1.20",
                    "keeps_running_after_logout": false,
                    "logout_linger_user": "bob"
                },
                {
                    "id": "m3",
                    "name": "sandbox",
                    "state": "connected",
                    "version": "0.1.23",
                    "temporary": true
                },
                {
                    "id": "m4",
                    "name": "offline-box",
                    "state": "disconnected",
                    "version": "0.1.23"
                },
                {
                    "id": "m5",
                    "name": "err-box",
                    "state": "error",
                    "why": "ssh refused",
                    "version": "0.1.23"
                }
            ]
        }),
    };

    let machines = list_hc_machines(&client).unwrap();
    assert_eq!(
        machines,
        vec![
            HcMachine {
                id: "m1".into(),
                name: "lab".into(),
                connected: true,
                why: None,
                logout_warning: Some(LogoutWarning {
                    linger_user: Some("alice".into()),
                }),
            },
            HcMachine {
                id: "m2".into(),
                name: "old-box".into(),
                connected: true,
                why: None,
                logout_warning: None,
            },
            HcMachine {
                id: "m4".into(),
                name: "offline-box".into(),
                connected: false,
                why: Some("disconnected".into()),
                logout_warning: None,
            },
            HcMachine {
                id: "m5".into(),
                name: "err-box".into(),
                connected: false,
                why: Some("ssh refused".into()),
                logout_warning: None,
            },
        ]
    );
}

#[test]
fn parse_hc_machines_returns_empty_for_missing_array() {
    assert!(parse_hc_machines(&json!({})).is_empty());
    assert!(parse_hc_machines(&json!({ "machines": null })).is_empty());
}

#[test]
fn build_machine_bridge_env_isolates_home_and_serializes_core_env_unix() {
    let mut host = IndexMap::new();
    host.insert("PATH".into(), "/usr/bin:/bin".into());
    host.insert("LANG".into(), "en_US.UTF-8".into());
    host.insert("HOME".into(), "/home/user".into());
    host.insert("HC_SOCKET".into(), "/run/hc.sock".into());
    host.insert("XDG_RUNTIME_DIR".into(), "/run/user/1000".into());
    host.insert("SECRET_TOKEN".into(), "must-not-leak".into());

    let (dir, home, env) = build_machine_bridge_env(
        "id-123",
        "lab",
        "/var/state",
        "/usr/local/bin/hc",
        &host,
        Platform::Linux,
    )
    .unwrap();

    assert_eq!(dir, "/var/state/hc-machines/id-123");
    assert_eq!(home, "/var/state/hc-machines/id-123/home");
    assert_eq!(env.get("HOME").map(String::as_str), Some(home.as_str()));
    assert!(!env.contains_key("USERPROFILE"));
    assert!(!env.contains_key("SECRET_TOKEN"));
    assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
    assert_eq!(
        env.get("OVIS_RUNTIME").map(String::as_str),
        Some("herdr-core")
    );
    assert_eq!(env.get("OVIS_HC_MACHINE").map(String::as_str), Some("lab"));
    assert_eq!(
        env.get("OVIS_HC_MACHINE_ID").map(String::as_str),
        Some("id-123")
    );
    assert_eq!(
        env.get("OVIS_HC_BIN").map(String::as_str),
        Some("/usr/local/bin/hc")
    );

    let core_env: Value = serde_json::from_str(env.get("OVIS_HC_ENV").unwrap()).unwrap();
    assert_eq!(core_env["HOME"], "/home/user");
    assert_eq!(core_env["HC_SOCKET"], "/run/hc.sock");
    assert_eq!(core_env["XDG_RUNTIME_DIR"], "/run/user/1000");
    assert!(core_env.get("SECRET_TOKEN").is_none());
}

#[test]
fn build_machine_bridge_env_sets_userprofile_on_windows() {
    let mut host = IndexMap::new();
    host.insert("PATH".into(), "C:\\Windows\\System32".into());
    host.insert("APPDATA".into(), "C:\\Users\\u\\AppData\\Roaming".into());

    let (dir, home, env) = build_machine_bridge_env(
        "win-1",
        "workstation",
        "C:\\ovis-state",
        "C:\\bin\\hc.exe",
        &host,
        Platform::Win32,
    )
    .unwrap();

    assert_eq!(dir, "C:\\ovis-state\\hc-machines\\win-1");
    assert_eq!(home, "C:\\ovis-state\\hc-machines\\win-1\\home");
    assert_eq!(
        env.get("USERPROFILE").map(String::as_str),
        Some(home.as_str())
    );
}

#[test]
fn build_machine_bridge_command_supports_dev_and_compiled() {
    assert_eq!(
        build_machine_bridge_command("/usr/bin/bun", "/app", false),
        [
            "/usr/bin/bun".to_owned(),
            "/app/server/herdr-core/machine-entry.ts".to_owned()
        ]
    );
    assert_eq!(
        build_machine_bridge_command("/app/ovis", "/app", true),
        ["/app/ovis".to_owned(), "machine".to_owned()]
    );
}

#[test]
fn start_machine_bridge_creates_home_dir_and_returns_loopback_endpoint() {
    let tmp = TempDir::new().unwrap();
    let mut launcher = FakeLauncher::new(MachineBridgeSpawnOutcome::Ready {
        port: 41234,
        token: "tok-xyz".into(),
    });
    let host = IndexMap::new();

    let bridge = start_machine_bridge(
        "m-abc",
        "lab",
        tmp.path().to_str().unwrap(),
        "/usr/bin/hc",
        &host,
        Platform::Linux,
        "/usr/bin/bun",
        "/app",
        false,
        false,
        &mut launcher,
    )
    .unwrap();

    assert_eq!(bridge.endpoint.url, "http://127.0.0.1:41234");
    assert_eq!(bridge.endpoint.token, "tok-xyz");
    let home = tmp.path().join("hc-machines").join("m-abc").join("home");
    assert!(home.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert_eq!(launcher.force_killed, 0);
}

#[test]
fn start_machine_bridge_force_kills_on_early_exit_timeout_or_abort() {
    let tmp = TempDir::new().unwrap();
    let host = IndexMap::new();

    // Early exit
    let mut launcher =
        FakeLauncher::new(MachineBridgeSpawnOutcome::ExitedBeforeReady { code: Some(1) });
    let err = start_machine_bridge(
        "m1",
        "lab",
        tmp.path().to_str().unwrap(),
        "/usr/bin/hc",
        &host,
        Platform::Linux,
        "/usr/bin/bun",
        "/app",
        true,
        false,
        &mut launcher,
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("stopped before it answered (exit 1)"));
    assert_eq!(launcher.force_killed, 1);

    // Timeout
    let mut launcher = FakeLauncher::new(MachineBridgeSpawnOutcome::TimedOut);
    let err = start_machine_bridge(
        "m2",
        "lab",
        tmp.path().to_str().unwrap(),
        "/usr/bin/hc",
        &host,
        Platform::Linux,
        "/usr/bin/bun",
        "/app",
        true,
        false,
        &mut launcher,
    )
    .unwrap_err();
    assert!(err.to_string().contains("did not start within 30s"));
    assert_eq!(launcher.force_killed, 1);

    // Pre-aborted
    let mut launcher = FakeLauncher::new(MachineBridgeSpawnOutcome::Ready {
        port: 1,
        token: "t".into(),
    });
    let err = start_machine_bridge(
        "m3",
        "lab",
        tmp.path().to_str().unwrap(),
        "/usr/bin/hc",
        &host,
        Platform::Linux,
        "/usr/bin/bun",
        "/app",
        true,
        true,
        &mut launcher,
    )
    .unwrap_err();
    assert!(err.to_string().contains("was stopped before it answered"));
    assert!(launcher.last_spec.is_none());
}
