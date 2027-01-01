//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/terminal-env.contract.test.ts`.
//!
//! Runs deterministically offline using an in-memory fake core and login-shell probe so zero
//! external `OVIS_TEST_HC_BIN` binary is required.

use std::cell::RefCell;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ovis_herdr_adapter_core::{HcError, MachineExecResult, StopOptions};
use ovis_herdr_adapter_events::StubSocketProbe;
use ovis_herdr_core_proto::{CoreInfo, HelloInfo, Platform};
use ovis_herdr_env::discovery::FoundHc;
use ovis_herdr_runtime_misc::{
    core_environment, EnvMap, HerdrCoreRuntime, LoginEnvProbe, LoginEnvProbeResult, RealRuntimeFs,
    TerminalEnvHcClient, TerminalEnvOptions, TerminalEnvProvider, UserTerminalEnvCache,
};
use serde_json::{json, Value};
use tempfile::TempDir;

struct ProfileProbe;

impl LoginEnvProbe for ProfileProbe {
    fn probe(
        &self,
        _shell: &str,
        _env: &EnvMap,
        _cwd: &str,
        _timeout_ms: u64,
    ) -> LoginEnvProbeResult {
        let mut out = EnvMap::new();
        out.insert("GH_TOKEN".into(), "from-profile".into());
        out.insert("PATH".into(), "/usr/bin:/bin".into());
        LoginEnvProbeResult {
            value: Some(out),
            reason: None,
        }
    }
}

struct AgentStartedCore {
    restarted_env: RefCell<Option<EnvMap>>,
}

impl TerminalEnvHcClient for AgentStartedCore {
    fn hello(&self) -> Result<HelloInfo, HcError> {
        Ok(HelloInfo {
            version: "0.1.23".into(),
            core: CoreInfo {
                id: "agent-core".into(),
                name: "pc".into(),
            },
            methods: vec![],
            features: vec!["restart_environment".into()],
            logout_warning: None,
        })
    }

    fn server_status(&self) -> Result<Value, HcError> {
        Ok(json!({ "pid": 555, "holder": null, "holders": [] }))
    }

    fn machine_exec(
        &self,
        _argv: &[String],
        _timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError> {
        Ok(MachineExecResult {
            code: 0,
            stdout: BASE64.encode(b"PATH=/usr/bin:/bin\0NO_COLOR=1\0TERM=dumb\0COLORTERM=\0"),
            stderr: String::new(),
            timed_out: false,
            truncated: false,
        })
    }

    fn server_restart(&self, environment: &EnvMap) -> Result<Value, HcError> {
        *self.restarted_env.borrow_mut() = Some(environment.clone());
        Ok(json!({ "stopped": true }))
    }
}

#[test]
fn contract_gives_moved_panes_user_login_env_in_colour_over_agent_started_core() {
    let mut starter = EnvMap::new();
    starter.insert("HOME".into(), "/home/test".into());
    starter.insert("PATH".into(), "/usr/bin:/bin".into());
    starter.insert("SHELL".into(), "/bin/sh".into());
    starter.insert("TERM".into(), "dumb".into());
    starter.insert("NO_COLOR".into(), "1".into());

    let mut cache = UserTerminalEnvCache::new();
    let read = cache.user_terminal_env(
        &TerminalEnvOptions {
            env: starter.clone(),
            shell: Some(Some("/bin/sh".into())),
            platform: Platform::Linux,
            ..TerminalEnvOptions::default()
        },
        &ProfileProbe,
    );
    assert!(read.answered);

    let core = AgentStartedCore {
        restarted_env: RefCell::new(None),
    };
    let mut provider = TerminalEnvProvider::new(starter, None, Platform::Linux);
    let pane_env = provider
        .resolve(&read.env, || {
            core_environment(&core, |_| None, Platform::Linux)
        })
        .unwrap();

    assert_eq!(
        pane_env.get("GH_TOKEN").map(String::as_str),
        Some("from-profile")
    );
    assert_eq!(pane_env.get("NO_COLOR").map(String::as_str), Some(""));
    assert_eq!(
        pane_env.get("TERM").map(String::as_str),
        Some("xterm-256color")
    );
    assert_eq!(
        pane_env.get("COLORTERM").map(String::as_str),
        Some("truecolor")
    );
}

#[test]
fn contract_gives_herdr_core_server_workspace_panes_user_login_env_and_fixes_running_core() {
    let tmp = TempDir::new().unwrap();
    let mut env = EnvMap::new();
    env.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    env.insert("SHELL".into(), "/bin/sh".into());
    env.insert("NO_COLOR".into(), "1".into());

    let mut cache = UserTerminalEnvCache::new();
    let read = cache.user_terminal_env(
        &TerminalEnvOptions {
            env: env.clone(),
            shell: Some(Some("/bin/sh".into())),
            platform: Platform::Linux,
            ..TerminalEnvOptions::default()
        },
        &ProfileProbe,
    );
    assert!(read.answered);

    let core = AgentStartedCore {
        restarted_env: RefCell::new(None),
    };
    let core_probe = StubSocketProbe::new(true, true);
    let adapter_probe = StubSocketProbe::new(false, false);

    let mut rt = HerdrCoreRuntime::new();
    let mut started = rt
        .start_runtime(
            &tmp.path().join("ovis-state"),
            &mut env,
            Platform::Linux,
            None,
            |_| {
                Ok(Some(FoundHc {
                    bin: "/usr/bin/hc".into(),
                    version: "0.1.23".into(),
                    instead_of: None,
                }))
            },
            || Ok(read.env.clone()),
            &core_probe,
            &adapter_probe,
            &RealRuntimeFs,
            Some(&core),
            Some(&cache),
        )
        .unwrap()
        .unwrap();

    assert!(started.core_runs);
    assert!(started.core_restarted);
    let restarted = core.restarted_env.borrow().clone().expect("core restarted");
    assert!(!restarted.contains_key("NO_COLOR"));
    assert_eq!(
        restarted.get("PATH").map(String::as_str),
        Some("/usr/bin:/bin")
    );
    assert_eq!(
        rt.terminal_environment()
            .get("GH_TOKEN")
            .map(String::as_str),
        Some("from-profile")
    );
    assert_eq!(
        rt.terminal_environment().get("TERM").map(String::as_str),
        Some("xterm-256color")
    );
    assert_eq!(
        rt.terminal_environment()
            .get("COLORTERM")
            .map(String::as_str),
        Some("truecolor")
    );

    rt.stop_runtime(&mut started, StopOptions::default());
}
