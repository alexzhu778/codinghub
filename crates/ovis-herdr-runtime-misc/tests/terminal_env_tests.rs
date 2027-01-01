//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/terminal-env.test.ts`.

use std::cell::RefCell;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ovis_herdr_adapter_core::{HcError, MachineExecResult};
use ovis_herdr_core_proto::{CoreInfo, HelloInfo, Platform};
use ovis_herdr_runtime_misc::{
    core_env_fix, core_environment, core_start_env, env_after_command, fix_core_environment,
    for_core, login_terminal_env, with_shell_hook, with_terminal_command, write_shell_hooks,
    EnvMap, LoginEnvProbe, LoginEnvProbeResult, TerminalEnvHcClient, TerminalEnvOptions,
    TerminalEnvProvider, UserTerminalEnvCache, INSTALLER_MARK,
};
use serde_json::{json, Value};
use tempfile::TempDir;

fn env_of(pairs: &[(&str, &str)]) -> EnvMap {
    let mut m = EnvMap::new();
    for &(k, v) in pairs {
        m.insert(k.to_owned(), v.to_owned());
    }
    m
}

struct StubProbe {
    result: RefCell<LoginEnvProbeResult>,
}

impl StubProbe {
    fn ok(env: EnvMap) -> Self {
        Self {
            result: RefCell::new(LoginEnvProbeResult {
                value: Some(env),
                reason: None,
            }),
        }
    }

    fn fail(reason: &str) -> Self {
        Self {
            result: RefCell::new(LoginEnvProbeResult {
                value: None,
                reason: Some(reason.to_owned()),
            }),
        }
    }
}

impl LoginEnvProbe for StubProbe {
    fn probe(
        &self,
        _shell: &str,
        _env: &EnvMap,
        _cwd: &str,
        _timeout_ms: u64,
    ) -> LoginEnvProbeResult {
        self.result.borrow().clone()
    }
}

struct FakeTermHc {
    features: Vec<String>,
    status: Value,
    exec_result: MachineExecResult,
    calls: RefCell<Vec<String>>,
    restarts: RefCell<Vec<EnvMap>>,
}

impl FakeTermHc {
    fn new(features: Vec<&str>, status: Value) -> Self {
        Self {
            features: features.into_iter().map(str::to_owned).collect(),
            status,
            exec_result: MachineExecResult::default(),
            calls: RefCell::new(Vec::new()),
            restarts: RefCell::new(Vec::new()),
        }
    }
}

impl TerminalEnvHcClient for FakeTermHc {
    fn hello(&self) -> Result<HelloInfo, HcError> {
        Ok(HelloInfo {
            version: "0.1.23".into(),
            core: CoreInfo {
                id: "c".into(),
                name: "pc".into(),
            },
            methods: vec![],
            features: self.features.clone(),
            logout_warning: None,
        })
    }

    fn server_status(&self) -> Result<Value, HcError> {
        self.calls.borrow_mut().push("server.status".into());
        Ok(self.status.clone())
    }

    fn machine_exec(
        &self,
        argv: &[String],
        _timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError> {
        self.calls
            .borrow_mut()
            .push(format!("machine.exec {}", argv.join(" ")));
        Ok(self.exec_result.clone())
    }

    fn server_restart(&self, environment: &EnvMap) -> Result<Value, HcError> {
        self.calls.borrow_mut().push("server.restart".into());
        self.restarts.borrow_mut().push(environment.clone());
        Ok(json!({ "stopped": true }))
    }
}

#[test]
fn with_terminal_command_prepends_desktop_app_cli_once_and_sets_ovis_cli() {
    let folder = "/Application Support/Ovis/cli";
    let base = env_of(&[
        ("PATH", "/usr/bin:/bin"),
        ("OVIS_TERMINAL_COMMAND_DIR", folder),
    ]);
    let got = with_terminal_command(
        &env_of(&[("PATH", "/home/me/bin:/usr/bin")]),
        &base,
        Platform::Linux,
    );
    assert_eq!(
        got.get("PATH").map(String::as_str),
        Some("/Application Support/Ovis/cli:/home/me/bin:/usr/bin")
    );
    assert_eq!(
        got.get("OVIS_CLI").map(String::as_str),
        Some("/Application Support/Ovis/cli/ovis")
    );

    let from_base = with_terminal_command(&EnvMap::new(), &base, Platform::Linux);
    assert_eq!(
        from_base.get("PATH").map(String::as_str),
        Some("/Application Support/Ovis/cli:/usr/bin:/bin")
    );

    let dedup = with_terminal_command(
        &env_of(&[("PATH", "/usr/bin:/Application Support/Ovis/cli")]),
        &base,
        Platform::Linux,
    );
    assert_eq!(
        dedup.get("PATH").map(String::as_str),
        Some("/Application Support/Ovis/cli:/usr/bin")
    );

    // Empty entry (current dir) preserved
    let empty_entry =
        with_terminal_command(&env_of(&[("PATH", ":/usr/bin")]), &base, Platform::Linux);
    assert_eq!(
        empty_entry.get("PATH").map(String::as_str),
        Some("/Application Support/Ovis/cli::/usr/bin")
    );

    // Relative dir ignored
    let rel = with_terminal_command(
        &env_of(&[("TERM", "x")]),
        &env_of(&[
            ("PATH", "/bin"),
            ("OVIS_TERMINAL_COMMAND_DIR", "relative/cli"),
        ]),
        Platform::Linux,
    );
    assert_eq!(rel, env_of(&[("TERM", "x")]));

    // coreStartEnv merges PATH and puts desktop dir first
    let start = core_start_env(
        &env_of(&[
            ("PATH", "/home/me/bin:/usr/bin"),
            ("OVIS_TERMINAL_COMMAND_DIR", folder),
        ]),
        &env_of(&[("PATH", "/usr/bin")]),
        Platform::Linux,
    );
    assert_eq!(
        start.get("PATH").map(String::as_str),
        Some("/Application Support/Ovis/cli:/usr/bin:/home/me/bin")
    );
}

#[test]
fn with_terminal_command_detects_install_sh_launcher_only_by_marker() {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let home = dir.path().to_string_lossy().into_owned();
    let bin_str = bin.to_string_lossy().into_owned();
    let base = env_of(&[("HOME", &home), ("PATH", "/usr/bin:/bin")]);

    std::fs::write(bin.join("ovis"), "#!/bin/sh\n# someone's own ovis\n").unwrap();
    assert_eq!(
        with_terminal_command(&env_of(&[("PATH", "/usr/bin")]), &base, Platform::Linux),
        env_of(&[("PATH", "/usr/bin")])
    );

    std::fs::write(bin.join("ovis"), format!("#!/bin/sh\n{INSTALLER_MARK}\n")).unwrap();
    let appended = with_terminal_command(&env_of(&[("PATH", "/usr/bin")]), &base, Platform::Linux);
    assert_eq!(
        appended.get("PATH").map(String::as_str),
        Some(format!("/usr/bin:{bin_str}").as_str())
    );
    assert_eq!(
        appended.get("OVIS_CLI").map(String::as_str),
        Some(format!("{bin_str}/ovis").as_str())
    );

    let existing = with_terminal_command(
        &env_of(&[("PATH", &format!("/opt/x:{bin_str}:/usr/bin"))]),
        &base,
        Platform::Linux,
    );
    assert_eq!(
        existing.get("PATH").map(String::as_str),
        Some(format!("/opt/x:{bin_str}:/usr/bin").as_str())
    );

    // Desktop app wins over install.sh
    let mut both = base;
    both.insert("OVIS_TERMINAL_COMMAND_DIR".into(), "/app/cli".into());
    let wins = with_terminal_command(&env_of(&[("PATH", "/usr/bin")]), &both, Platform::Linux);
    assert_eq!(
        wins.get("PATH").map(String::as_str),
        Some("/app/cli:/usr/bin")
    );
    assert_eq!(
        wins.get("OVIS_CLI").map(String::as_str),
        Some("/app/cli/ovis")
    );
}

#[test]
fn with_shell_hook_and_write_shell_hooks_configure_zsh_and_bash_lazily() {
    let env = env_of(&[("PATH", "/app/cli:/usr/bin"), ("OVIS_CLI", "/app/cli/ovis")]);

    let mut zsh_in = env.clone();
    zsh_in.insert("SHELL".into(), "/bin/zsh".into());
    let zsh_out = with_shell_hook(&zsh_in, &EnvMap::new(), "/s/zsh", Platform::Linux);
    assert_eq!(zsh_out.get("ZDOTDIR").map(String::as_str), Some("/s/zsh"));
    assert!(!zsh_out.contains_key("OVIS_ZDOTDIR"));

    let zsh_own = with_shell_hook(
        &env,
        &env_of(&[("SHELL", "/bin/zsh"), ("ZDOTDIR", "/home/me/.config/zsh")]),
        "/s/zsh",
        Platform::Linux,
    );
    assert_eq!(zsh_own.get("ZDOTDIR").map(String::as_str), Some("/s/zsh"));
    assert_eq!(
        zsh_own.get("OVIS_ZDOTDIR").map(String::as_str),
        Some("/home/me/.config/zsh")
    );

    let mut bash_in = env.clone();
    bash_in.insert("SHELL".into(), "/bin/bash".into());
    bash_in.insert("PROMPT_COMMAND".into(), "history -a".into());
    let bash_out = with_shell_hook(&bash_in, &EnvMap::new(), "/s/zsh", Platform::Linux);
    assert!(bash_out["PROMPT_COMMAND"].ends_with("; history -a"));

    // Fish and missing OVIS_CLI get no hook
    let mut fish_in = env;
    fish_in.insert("SHELL".into(), "/usr/bin/fish".into());
    assert_eq!(
        with_shell_hook(&fish_in, &EnvMap::new(), "/s/zsh", Platform::Linux),
        fish_in
    );
    let no_cli = env_of(&[("PATH", "/usr/bin"), ("SHELL", "/bin/zsh")]);
    assert_eq!(
        with_shell_hook(&no_cli, &EnvMap::new(), "/s/zsh", Platform::Linux),
        no_cli
    );

    // TerminalEnvProvider writes hooks lazily on first resolve
    let tmp = TempDir::new().unwrap();
    let hooks = tmp.path().join("shell");
    let mut provider = TerminalEnvProvider::new(
        env_of(&[
            ("PATH", "/usr/bin"),
            ("SHELL", "/bin/zsh"),
            ("OVIS_TERMINAL_COMMAND_DIR", "/app/cli"),
        ]),
        Some(hooks.to_string_lossy().into_owned()),
        Platform::Linux,
    );
    assert!(!hooks.exists());
    let resolved = provider.resolve(&EnvMap::new(), || None).unwrap();
    assert_eq!(
        resolved.get("ZDOTDIR").map(String::as_str),
        Some(hooks.to_string_lossy().as_ref())
    );
    assert!(hooks.join(".zshenv").is_file());

    // Direct write_shell_hooks works too
    let hooks2 = tmp.path().join("shell2");
    write_shell_hooks(hooks2.to_str().unwrap()).unwrap();
    assert!(hooks2.join(".zshenv").is_file());
}

#[test]
fn login_terminal_env_filters_agent_server_session_and_bun_be_bun_vars() {
    let source = env_of(&[
        ("HOME", "/tmp"),
        ("PATH", "/usr/bin:/bin"),
        ("SHELL", "/bin/sh"),
        ("LANG", "C.UTF-8"),
        ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
        ("TERM", "dumb"),
        ("NO_COLOR", "1"),
        ("PORT", "7317"),
        ("OVIS_TOKEN", "secret"),
        ("HERDR_PANE_ID", "w1:p1"),
        ("HC_TERMINAL_ID", "t9"),
    ]);
    let probe = StubProbe::ok(env_of(&[
        ("HOME", "/tmp"),
        ("PATH", "/usr/bin:/bin"),
        ("GH_TOKEN", "from-profile"),
        ("BUN_BE_BUN", "1"),
        ("SSH_AUTH_SOCK", "/tmp/probe.sock"),
        ("GPG_TTY", "not a tty"),
        ("DISPLAY", ":9"),
        ("PORT", "7317"),
        ("OVIS_TOKEN", "secret"),
        ("HERDR_PANE_ID", "w1:p1"),
        ("HC_TERMINAL_ID", "t9"),
        ("PWD", "/tmp"),
        ("SHLVL", "2"),
    ]));
    let opts = TerminalEnvOptions {
        env: source.clone(),
        shell: Some(Some("/bin/sh".into())),
        platform: Platform::Linux,
        ..TerminalEnvOptions::default()
    };
    let env = login_terminal_env(&opts, &probe);
    assert_eq!(
        env.get("GH_TOKEN").map(String::as_str),
        Some("from-profile")
    );
    assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
    assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
    for blocked in [
        "BUN_BE_BUN",
        "SSH_AUTH_SOCK",
        "GPG_TTY",
        "DISPLAY",
        "PORT",
        "OVIS_TOKEN",
        "HERDR_PANE_ID",
        "HC_TERMINAL_ID",
        "PWD",
        "SHLVL",
        "HOME",
        "PATH",
    ] {
        assert!(!env.contains_key(blocked), "unexpected key {blocked}");
    }

    // Failed probe still returns colour and is not cached by UserTerminalEnvCache
    let mut cache = UserTerminalEnvCache::new();
    let fail = StubProbe::fail("exit 3");
    let first = cache.user_terminal_env(&opts, &fail);
    assert!(!first.answered);
    assert_eq!(
        first.env.get("TERM").map(String::as_str),
        Some("xterm-256color")
    );
    assert!(cache.answered_terminal_env(&source).is_none());

    let ok1 = StubProbe::ok(env_of(&[("GH_TOKEN", "first")]));
    let second = cache.user_terminal_env(&opts, &ok1);
    assert!(second.answered);
    assert_eq!(
        second.env.get("GH_TOKEN").map(String::as_str),
        Some("first")
    );
    let ok2 = StubProbe::ok(env_of(&[("GH_TOKEN", "second")]));
    let third = cache.user_terminal_env(&opts, &ok2);
    assert_eq!(third.env.get("GH_TOKEN").map(String::as_str), Some("first"));
}

#[test]
fn for_core_and_core_start_env_merge_path_and_no_color() {
    let terminal = env_of(&[("PATH", "/login/bin:/usr/bin"), ("GH_TOKEN", "t")]);
    assert_eq!(
        for_core(&terminal, &env_of(&[("PATH", "/usr/bin:/core/tools")])),
        env_of(&[
            ("PATH", "/login/bin:/usr/bin:/core/tools"),
            ("GH_TOKEN", "t")
        ])
    );
    assert_eq!(
        for_core(&terminal, &env_of(&[("NO_COLOR", "1")])),
        env_of(&[
            ("PATH", "/login/bin:/usr/bin"),
            ("GH_TOKEN", "t"),
            ("NO_COLOR", "")
        ])
    );
    assert_eq!(
        for_core(
            &env_of(&[("NO_COLOR", "yes")]),
            &env_of(&[("NO_COLOR", "1")])
        ),
        env_of(&[("NO_COLOR", "yes")])
    );

    let server = env_of(&[
        ("HOME", "/home/u"),
        ("HC_SESSION", "s"),
        ("HC_SOCKET", "/r/hc.sock"),
        ("XDG_RUNTIME_DIR", "/r"),
        ("XDG_STATE_HOME", "/st"),
        ("NO_COLOR", "1"),
        ("PATH", "/a"),
    ]);
    let term = env_of(&[
        ("HOME", "/elsewhere"),
        ("XDG_RUNTIME_DIR", "/x"),
        ("XDG_STATE_HOME", "/y"),
        ("XDG_CONFIG_HOME", "/z"),
        ("HC_SESSION", "other"),
        ("NO_COLOR", ""),
        ("PATH", "/b"),
        ("GH_TOKEN", "from-profile"),
    ]);
    let start = core_start_env(&server, &term, Platform::Linux);
    assert_eq!(start.get("HOME").map(String::as_str), Some("/home/u"));
    assert_eq!(start.get("HC_SESSION").map(String::as_str), Some("s"));
    assert!(!start.contains_key("XDG_CONFIG_HOME"));
    assert_eq!(start.get("PATH").map(String::as_str), Some("/b:/a"));
    assert_eq!(start.get("NO_COLOR").map(String::as_str), Some(""));
    assert_eq!(
        start.get("GH_TOKEN").map(String::as_str),
        Some("from-profile")
    );
}

#[test]
fn core_environment_reads_holder_or_exec_env_and_respects_restart_environment_feature() {
    let mut read_pids = Vec::new();
    let hc = FakeTermHc::new(
        vec![],
        json!({ "pid": 10, "holder": { "pid": 11 }, "holders": [{ "pid": 11 }] }),
    );
    core_environment(
        &hc,
        |pid| {
            read_pids.push(pid);
            Some(EnvMap::new())
        },
        Platform::Linux,
    );
    assert_eq!(read_pids, vec![11]);

    // macOS with no holder calls machine.exec /usr/bin/env -0
    let mut mac = FakeTermHc::new(vec![], json!({ "pid": 10, "holder": null, "holders": [] }));
    mac.exec_result = MachineExecResult {
        code: 0,
        stdout: BASE64.encode(b"PATH=/usr/bin:/core/tools\0NO_COLOR=1\0MULTI=a\nb=c\0"),
        stderr: String::new(),
        timed_out: false,
        truncated: false,
    };
    let got = core_environment(&mac, |_| panic!("must not read pid"), Platform::Darwin).unwrap();
    assert_eq!(
        got.get("PATH").map(String::as_str),
        Some("/usr/bin:/core/tools")
    );
    assert_eq!(got.get("NO_COLOR").map(String::as_str), Some("1"));
    assert_eq!(got.get("MULTI").map(String::as_str), Some("a\nb=c"));
    assert_eq!(
        *mac.calls.borrow(),
        vec!["server.status", "machine.exec /usr/bin/env -0"]
    );

    // Core advertising restart_environment skips holder PID and calls machine.exec directly
    let mut restartable = FakeTermHc::new(
        vec!["restart_environment"],
        json!({ "pid": 10, "holder": { "pid": 11 }, "holders": [{ "pid": 11 }] }),
    );
    restartable.exec_result = MachineExecResult {
        code: 0,
        stdout: BASE64.encode(b"PATH=/usr/bin\0"),
        stderr: String::new(),
        timed_out: false,
        truncated: false,
    };
    let got = core_environment(
        &restartable,
        |_| panic!("must not read pid"),
        Platform::Linux,
    )
    .unwrap();
    assert_eq!(got, env_of(&[("PATH", "/usr/bin")]));
    assert_eq!(
        *restartable.calls.borrow(),
        vec!["machine.exec /usr/bin/env -0"]
    );
}

#[test]
fn env_after_command_parses_macos_ps_wwe_and_rejects_ambiguous_duplicates() {
    let command =
        "/Users/u/Library/Application Support/Ovis/bin/herdr-core hold --socket /tmp/x.sock\n";
    let with_env = format!(
        "{} HOME=/Users/u NO_COLOR=1 PATH=/usr/bin:/Users/u/My Tools/bin TMPDIR=/var/folders/T/\n",
        command.trim_end()
    );
    assert_eq!(
        env_after_command(command, &with_env),
        Some(env_of(&[
            ("HOME", "/Users/u"),
            ("NO_COLOR", "1"),
            ("PATH", "/usr/bin:/Users/u/My Tools/bin"),
            ("TMPDIR", "/var/folders/T/"),
        ]))
    );
    assert_eq!(env_after_command(command, command), Some(EnvMap::new()));
    assert_eq!(env_after_command(command, "/bin/zsh HOME=/x\n"), None);
    assert_eq!(
        env_after_command(
            command,
            &format!("{command} PATH=/core/bin OPTIONS=debug PATH=/other\n")
        ),
        None
    );
}

#[test]
fn core_env_fix_and_fix_core_environment_restart_only_when_needed_and_supported() {
    let login = env_of(&[("PATH", "/home/u/.local/bin:/usr/bin"), ("EDITOR", "vim")]);
    assert_eq!(
        core_env_fix(
            &env_of(&[
                ("PATH", "/usr/bin"),
                ("NO_COLOR", "1"),
                ("HOME", "/home/u"),
                ("AGENT", "x")
            ]),
            &login
        ),
        Some(env_of(&[
            ("PATH", "/home/u/.local/bin:/usr/bin"),
            ("HOME", "/home/u"),
            ("AGENT", "x"),
        ]))
    );
    assert_eq!(
        core_env_fix(
            &env_of(&[("PATH", "/usr/bin"), ("HOME", "/home/u")]),
            &login
        ),
        None
    );
    let mut login_nc = login.clone();
    login_nc.insert("NO_COLOR".into(), "1".into());
    assert_eq!(
        core_env_fix(
            &env_of(&[("PATH", "/usr/bin"), ("NO_COLOR", "1")]),
            &login_nc
        ),
        None
    );
    assert_eq!(
        core_env_fix(
            &env_of(&[("PATH", "/usr/bin"), ("NO_COLOR", "1")]),
            &EnvMap::new()
        ),
        Some(env_of(&[("PATH", "/usr/bin")]))
    );

    let hc_old = FakeTermHc::new(vec![], json!({}));
    assert!(
        !fix_core_environment(&hc_old, &env_of(&[("PATH", "/usr/bin")]), |_| {
            Some(env_of(&[("PATH", "/usr/bin"), ("NO_COLOR", "1")]))
        })
        .unwrap()
    );
    assert!(hc_old.restarts.borrow().is_empty());

    let hc_new = FakeTermHc::new(vec!["restart_environment"], json!({}));
    assert!(
        fix_core_environment(&hc_new, &env_of(&[("PATH", "/usr/bin")]), |_| {
            Some(env_of(&[("PATH", "/usr/bin"), ("NO_COLOR", "1")]))
        })
        .unwrap()
    );
    assert_eq!(
        *hc_new.restarts.borrow(),
        vec![env_of(&[("PATH", "/usr/bin")])]
    );
}
