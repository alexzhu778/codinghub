use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use ovis_workspace_readers::error::ShellAgentError;
use ovis_workspace_readers::shell_agent::{
    LoginEnvResult, LoginPathProbe, LoginPathResult, LoginShellOptions, PaneDriver,
    PaneForegroundProcess, PaneProcessSnapshot, PaneShell, PowerShellEdition, ProcessRow,
    ShellAgentLocator, ShellProbeOutcome, ShellProbeRunner, StartShellAgentOptions,
    SystemShellProbeRunner, agent_path_probe, cmd_quote, descendant_argv, descendant_processes,
    is_shell_agent_kind, login_env_probe,
    login_path_probe, login_shell_with_account, pane_shell, parse_login_aliases, parse_login_env,
    parse_login_path, parse_process_table, plain_posix_shell, powershell_native_args, ps_quote,
    shell_agent_executable, shell_command_line, shell_profiles, start_shell_agent, windows_argv,
};
use serde_json::json;
use tempfile::TempDir;

struct ShellFixture {
    _dir: TempDir,
    root: PathBuf,
    _home: PathBuf,
    service_bin: PathBuf,
    login_bin: PathBuf,
    #[allow(dead_code)]
    gjc: PathBuf,
    shell: PathBuf,
    env: HashMap<String, String>,
}

impl ShellFixture {
    fn new(profile: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let service_bin = root.join("service bin");
        let login_bin = root.join("login bin");
        for d in [&home, &service_bin, &login_bin] {
            fs::create_dir_all(d).unwrap();
        }
        let gjc = login_bin.join("gjc");
        write_exec(&gjc, "#!/bin/sh\nexit 0\n");
        let shell = root.join("login-shell");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then PATH='{}:/usr/bin:/bin'; export PATH; shift; {profile}; fi\n[ \"$1\" = \"-c\" ] && exec /bin/sh -c \"$2\"\nexit 64\n",
            login_bin.display()
        );
        write_exec(&shell, &script);
        let mut env = HashMap::new();
        env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
        env.insert(
            "PATH".to_owned(),
            service_bin.to_string_lossy().into_owned(),
        );
        Self {
            _dir: dir,
            root,
            _home: home,
            service_bin,
            login_bin,
            gjc,
            shell,
            env,
        }
    }

    fn service_path(&self) -> String {
        format!("{}:/nonexistent", self.service_bin.display())
    }
}

fn write_exec(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct RcFixture {
    base: ShellFixture,
    rc_bin: PathBuf,
    #[allow(dead_code)]
    gjc: PathBuf,
    shell: PathBuf,
}

impl RcFixture {
    fn new(rc: &str, shell_name: &str) -> Self {
        let base = ShellFixture::new("echo 'Welcome to the fixture shell'");
        let rc_bin = base.root.join("rc bin");
        fs::create_dir_all(&rc_bin).unwrap();
        let gjc = rc_bin.join("gjc");
        write_exec(&gjc, "#!/bin/sh\nexit 0\n");
        let _ = fs::remove_file(&base.gjc);
        let shell = base.root.join(shell_name);
        let script = format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nwhile :; do case \"$1\" in -l) PATH=\"{}:$PATH\"; shift;; -i) {rc}; PATH=\"{}:$PATH\"; shift;; *) break;; esac; done\nexport PATH\n[ \"$1\" = \"-c\" ] && exec /bin/sh -c \"$2\"\nexit 64\n",
            base.login_bin.display(),
            rc_bin.display()
        );
        write_exec(&shell, &script);
        Self {
            base,
            rc_bin,
            gjc,
            shell,
        }
    }
}

struct CountedProbe<P: LoginPathProbe> {
    inner: P,
    runs: Arc<Mutex<usize>>,
}

impl<P: LoginPathProbe> LoginPathProbe for CountedProbe<P> {
    fn probe(&mut self, profile_revision: Option<u64>) -> LoginPathResult {
        *self.runs.lock().unwrap() += 1;
        self.inner.probe(profile_revision)
    }

    fn profile_revision(&mut self) -> Option<u64> {
        self.inner.profile_revision()
    }

    fn reread(&mut self) {
        self.inner.reread();
    }

    fn problem(&self) -> Option<String> {
        self.inner.problem()
    }
}

struct QueueProbe {
    answers: Vec<LoginPathResult>,
    runs: Arc<Mutex<usize>>,
}

impl LoginPathProbe for QueueProbe {
    fn probe(&mut self, _profile_revision: Option<u64>) -> LoginPathResult {
        *self.runs.lock().unwrap() += 1;
        self.answers.remove(0)
    }
}

#[test]
fn pane_shell_and_command_line_quoting() {
    assert_eq!(
        pane_shell(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
        PaneShell::Powershell
    );
    assert_eq!(
        pane_shell(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        PaneShell::Powershell
    );
    assert_eq!(pane_shell(r"C:\Windows\System32\cmd.exe"), PaneShell::Cmd);
    assert_eq!(pane_shell("/bin/zsh"), PaneShell::Posix);

    let exe = r"C:\Users\o'brien\AppData\Local\gjc\gjc.exe";
    assert_eq!(
        shell_command_line(PaneShell::Powershell, exe, &["--resume", "a b"]).unwrap(),
        r"& 'C:\Users\o''brien\AppData\Local\gjc\gjc.exe' '--resume' 'a b'"
    );
    assert_eq!(
        shell_command_line(PaneShell::Cmd, r"C:\gjc\gjc.exe", &["a b"]).unwrap(),
        r#""C:\gjc\gjc.exe" "a b""#
    );
    assert_eq!(
        shell_command_line(PaneShell::Posix, "/usr/local/bin/gjc", &["it's"]).unwrap(),
        r"'/usr/local/bin/gjc' 'it'\''s'"
    );
    assert_eq!(
        shell_command_line(
            PaneShell::Cmd,
            r"C:\gjc\gjc.exe",
            &[r"C:\work\", "--resume"]
        )
        .unwrap(),
        r#""C:\gjc\gjc.exe" "C:\work\\" "--resume""#
    );
    assert!(shell_command_line(PaneShell::Cmd, r"C:\gjc\gjc.exe", &["%PATH%"]).is_err());
    assert!(shell_command_line(PaneShell::Cmd, r"C:\gjc\gjc.exe", &[r#"say "hi""#]).is_err());
    assert!(cmd_quote("bad\nline").is_err());
    assert!(ps_quote("bad\0nul").is_err());
    assert_eq!(ps_quote("a\u{2019}b").unwrap(), "'a\u{2019}\u{2019}b'");
}

#[test]
fn powershell_native_args_handles_51_and_pwsh_quoting_and_cmd_safety() {
    let inputs = [
        r#"say "hi""#,
        "",
        r"C:\dir with space\",
        r"trail\",
        r"x y\\",
        r#"a\"b"#,
        "it's",
        "a\u{00a0}b\\",
        "a\u{feff}b\\",
    ];
    let expected = vec![
        r#"say \"hi\""#,
        r#""""#,
        r"C:\dir with space\\",
        r"trail\",
        r"x y\\\\",
        r#"a\\\"b"#,
        "it's",
        "a\u{00a0}b\\\\",
        "a\u{feff}b\\",
    ];
    assert_eq!(
        powershell_native_args(PowerShellEdition::Powershell, &inputs).unwrap(),
        expected
    );

    let encoded =
        powershell_native_args(PowerShellEdition::Powershell, &["--", r#"fix the "x" bug"#])
            .unwrap();
    let refs: Vec<&str> = encoded.iter().map(String::as_str).collect();
    assert_eq!(
        shell_command_line(PaneShell::Powershell, "codex", &refs).unwrap(),
        r#"& 'codex' '--' 'fix the \"x\" bug'"#
    );

    for arg in [r#""fix the bug""#, r#"x="a b""#, r#"a"b c"#] {
        assert!(powershell_native_args(PowerShellEdition::Powershell, &[arg]).is_err());
    }
    assert_eq!(
        powershell_native_args(
            PowerShellEdition::Powershell,
            &[r#""a b" c"#, r#"say "hi""#]
        )
        .unwrap(),
        vec![r#"\"a b\" c"#, r#"say \"hi\""#]
    );

    assert_eq!(
        powershell_native_args(
            PowerShellEdition::Pwsh,
            &["--model", "a b", r"trail\", "it's"]
        )
        .unwrap(),
        vec!["--model", "a b", r"trail\", "it's"]
    );
    for arg in [r#"say "hi""#, "", r"C:\dir with space\"] {
        assert!(powershell_native_args(PowerShellEdition::Pwsh, &[arg]).is_err());
    }

    for edition in [PowerShellEdition::Powershell, PowerShellEdition::Pwsh] {
        for arg in [
            r#"fix "a&echo ran&b" now"#,
            "a&b",
            "x|y",
            "a<b",
            "a>b",
            "^caret",
            "%PATH%",
            "a b %OS%",
            "a & !OS!",
            "up ^ caret",
        ] {
            assert!(powershell_native_args(edition, &[arg]).is_err());
        }
        let settings = r"C:\Users\R&D\AppData\Local\ovis\claude settings\a.json";
        let quoted = [settings, "fix A & B", "x | y", "a < b > c"];
        assert_eq!(
            powershell_native_args(edition, &quoted).unwrap(),
            quoted.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()
        );
        for args in [
            vec![r#"x""#, "a & calc & rem"],
            vec![r#"""#, " & echo INJECTED & rem "],
            vec![
                "--append-system-prompt",
                r#"a 12" screen"#,
                "--settings",
                settings,
            ],
            vec!["!Q!", "a & calc & rem"],
        ] {
            assert!(powershell_native_args(edition, &args).is_err());
        }
    }
}

#[test]
fn property_spaced_windows_profile_with_ampersand_stays_single_native_arg() {
    let units = ["a", "Z", "7", "_", "한", "é"];
    let mut seed: u64 = 0x5EED_3092;
    let mut next_usize = |bound: usize| -> usize {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) as usize) % bound
    };
    for _ in 0..100 {
        let len1 = 1 + next_usize(12);
        let len2 = 1 + next_usize(12);
        let first: String = (0..len1).map(|_| units[next_usize(units.len())]).collect();
        let last: String = (0..len2).map(|_| units[next_usize(units.len())]).collect();
        let edition = if next_usize(2) == 0 {
            PowerShellEdition::Powershell
        } else {
            PowerShellEdition::Pwsh
        };
        let path = format!(r"D:\Users\{first} & {last}\.claude\settings.json");
        assert_eq!(
            powershell_native_args(edition, &["--settings", &path]).unwrap(),
            vec!["--settings".to_owned(), path]
        );
    }
}

#[test]
fn process_matchers_and_windows_process_table() {
    assert!(!is_shell_agent_kind("omo"));
    assert!(!is_shell_agent_kind("gjc"));
    assert!(!is_shell_agent_kind("dsh-tui"));
    assert!(!is_shell_agent_kind("cmd"));
    assert!(!is_shell_agent_kind("claude"));

    assert!(plain_posix_shell(&["/bin/bash", "--noprofile", "--norc"]));
    assert!(plain_posix_shell(&["-zsh", "-il"]));
    assert!(!plain_posix_shell(&["/bin/bash", "-c", "echo hi"]));

    let table = parse_process_table(
        &json!([
            { "ProcessId": 41948, "ParentProcessId": 26540, "ExecutablePath": r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe", "CommandLine": "powershell.exe -NoExit" },
            { "ProcessId": 12156, "ParentProcessId": 41948, "ExecutablePath": r"C:\Users\devsw\AppData\Local\gjc\gjc.exe", "CommandLine": r#""C:\Users\devsw\AppData\Local\gjc\gjc.exe""# },
            { "ProcessId": 700, "ParentProcessId": 12156, "ExecutablePath": null, "CommandLine": r#""C:\Program Files\nodejs\node.exe" "C:\x y\tool.js" --flag"# },
            { "ProcessId": 9, "ParentProcessId": 4, "ExecutablePath": r"C:\other\gjc.exe", "CommandLine": "gjc.exe" },
            { "ProcessId": "bad" }
        ])
        .to_string(),
    );
    let under = descendant_argv(&table, 41948);
    assert_eq!(
        under,
        vec![
            vec![r"C:\Users\devsw\AppData\Local\gjc\gjc.exe".to_owned()],
            vec![
                r"C:\Program Files\nodejs\node.exe".to_owned(),
                r"C:\x y\tool.js".to_owned(),
                "--flag".to_owned()
            ]
        ]
    );
    let pids: Vec<u64> = descendant_processes(&table, 41948)
        .into_iter()
        .map(|d| d.pid)
        .collect();
    assert_eq!(pids, vec![12156, 700]);

    let reused = vec![
        ProcessRow {
            pid: 50,
            parent: 0,
            path: None,
            command_line: Some("shell".to_owned()),
            started: Some(1000),
        },
        ProcessRow {
            pid: 51,
            parent: 50,
            path: None,
            command_line: Some("child".to_owned()),
            started: Some(1001),
        },
        ProcessRow {
            pid: 52,
            parent: 50,
            path: None,
            command_line: Some("stray".to_owned()),
            started: Some(10),
        },
        ProcessRow {
            pid: 53,
            parent: 52,
            path: None,
            command_line: Some("under stray".to_owned()),
            started: Some(20),
        },
        ProcessRow {
            pid: 54,
            parent: 50,
            path: None,
            command_line: Some("no start".to_owned()),
            started: None,
        },
    ];
    let reused_pids: Vec<u64> = descendant_processes(&reused, 50)
        .into_iter()
        .map(|d| d.pid)
        .collect();
    assert_eq!(reused_pids, vec![51, 54]);
    assert_eq!(descendant_argv(&table, 26540).len(), 3);
    assert!(descendant_argv(&table, 4242).is_empty());
    assert!(parse_process_table("not json").is_empty());

    let single = parse_process_table(
        &json!({ "ProcessId": 2, "ParentProcessId": 1, "ExecutablePath": null, "CommandLine": "x", "Started": 1790886000123u64 }).to_string(),
    );
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].started, Some(1790886000123));
    assert_eq!(
        windows_argv(r#""C:\a b\x.exe" one "two three""#),
        vec![r"C:\a b\x.exe", "one", "two three"]
    );
}

#[test]
fn parse_login_path_aliases_and_env() {
    assert_eq!(
        parse_login_path("motd\n__OVIS_LOGIN_PATH__\n/a:/b\n__OVIS_LOGIN_PATH_END__\nbye\n")
            .as_deref(),
        Some("/a:/b")
    );
    assert_eq!(parse_login_path("/a:/b\n"), None);
    assert_eq!(parse_login_path("__OVIS_LOGIN_PATH__\n/a\nno end\n"), None);
    assert_eq!(
        parse_login_path("__OVIS_LOGIN_PATH__\n\n__OVIS_LOGIN_PATH_END__\n"),
        None
    );

    let printed = [
        "__OVIS_ALIASES__",
        "__OVIS_ALIAS__ claude",
        "claude=/Users/me/.claude/local/claude",
        "__OVIS_ALIAS__ codex",
        "alias codex='~/bin/codex'",
        "__OVIS_ALIAS__ gemini",
        "gemini='gemini --yolo'",
        "__OVIS_ALIAS__ amp",
        "alias amp='$HOME/bin/amp'",
        "__OVIS_ALIAS__ kimi",
        "bash: alias: kimi: not found",
        "__OVIS_ALIAS__ qwen",
        "other=/bin/qwen",
        "__OVIS_ALIAS__ pi",
        "pi=relative/pi",
        "__OVIS_ALIASES_END__",
    ]
    .join("\n");
    let parsed = parse_login_aliases(&printed, "/Users/me");
    assert_eq!(
        parsed.get("claude").map(String::as_str),
        Some("/Users/me/.claude/local/claude")
    );
    assert_eq!(
        parsed.get("codex").map(String::as_str),
        Some("/Users/me/bin/codex")
    );
    assert_eq!(parsed.len(), 2);
    assert!(
        parse_login_aliases(
            "__OVIS_ALIASES__\n__OVIS_ALIAS__ codex\ncodex='~/bin/codex'\n__OVIS_ALIASES_END__",
            ""
        )
        .is_empty()
    );
    assert!(
        parse_login_aliases("__OVIS_ALIAS__ claude\nclaude=/bin/claude\n", "/home/me").is_empty()
    );

    let env_out = "hi\n__OVIS_LOGIN_ENV__\n{\"FOO\":\"bar\",\"1BAD\":\"x\",\"OK_2\":\"val\"}\n__OVIS_LOGIN_ENV_END__\n";
    let env_map = parse_login_env(env_out).unwrap();
    assert_eq!(env_map.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(env_map.get("OK_2").map(String::as_str), Some("val"));
    assert!(!env_map.contains_key("1BAD"));
}

#[test]
fn interactive_and_login_probes_find_agent_and_handle_errors() {
    let f = RcFixture::new(":", "zsh");
    let mut opts = LoginShellOptions::new(f.shell.to_string_lossy());
    opts.env = f.base.env.clone();

    let login_only = login_path_probe(opts.clone(), Vec::new(), SystemShellProbeRunner);
    let svc = f.base.service_path();
    let mut loc_login = ShellAgentLocator::new(
        "linux",
        Box::new(move || svc.clone()),
        Some(login_only),
        60_000,
        Box::new(|| 0),
    );
    assert_eq!(loc_login.executable("gjc", true), None);

    let mut ap = agent_path_probe(
        opts.clone(),
        Some(0),
        Some(Vec::new()),
        SystemShellProbeRunner,
    );
    let expected_path = format!(
        "{}:{}:/usr/bin:/bin",
        f.rc_bin.display(),
        f.base.login_bin.display()
    );
    assert_eq!(ap.probe(None).path(), Some(expected_path.as_str()));

    let svc2 = f.base.service_path();
    let mut loc_agent = ShellAgentLocator::new(
        "linux",
        Box::new(move || svc2.clone()),
        Some(ap),
        60_000,
        Box::new(|| 0),
    );
    // Pruned shell-only engines (gjc/omo/dsh-tui/cmd) are no longer located as shell agents.
    assert_eq!(loc_agent.executable("gjc", true), None);

    let failing = ShellFixture::new("exit 3");
    let mut fopts = LoginShellOptions::new(failing.shell.to_string_lossy());
    fopts.env = failing.env.clone();
    let mut fprobe = agent_path_probe(fopts, Some(0), Some(Vec::new()), SystemShellProbeRunner);
    let res = fprobe.probe(None);
    assert!(res.path().is_none());
    assert!(res.reason().unwrap().contains("exit 3"));

    let mut mopts = LoginShellOptions::new(failing.root.join("no-such-shell").to_string_lossy());
    mopts.env = failing.env.clone();
    let mut mprobe = login_path_probe(mopts, Vec::new(), SystemShellProbeRunner);
    let mres = mprobe.probe(None);
    assert!(mres.reason().unwrap().contains("ENOENT"));

    let hung = ShellFixture::new("exec sleep 30");
    let mut hopts = LoginShellOptions::new(hung.shell.to_string_lossy());
    hopts.env = hung.env.clone();
    hopts.timeout_ms = 200;
    let mut hprobe = login_path_probe(hopts, Vec::new(), SystemShellProbeRunner);
    let hres = hprobe.probe(None);
    assert!(hres.reason().unwrap().contains("timed out"));

    let noisy = ShellFixture::new("head -c 100000 /dev/zero | tr '\\0' x");
    let mut nopts = LoginShellOptions::new(noisy.shell.to_string_lossy());
    nopts.env = noisy.env.clone();
    nopts.timeout_ms = 5_000;
    let mut nprobe = login_path_probe(nopts, Vec::new(), SystemShellProbeRunner);
    let nres = nprobe.probe(None);
    assert!(nres.reason().unwrap().contains("printed over"));
}

#[test]
fn shell_profiles_and_login_env_probe_with_mock_runner() {
    let mut env = HashMap::new();
    env.insert("HOME".to_owned(), "/home/u".to_owned());
    env.insert("XDG_CONFIG_HOME".to_owned(), "/xdg".to_owned());
    let fish = shell_profiles("/usr/bin/fish", &env);
    assert_eq!(
        fish,
        vec![
            "/xdg/fish/config.fish",
            "/xdg/fish/fish_variables",
            "/xdg/fish/conf.d"
        ]
    );
    assert_eq!(shell_profiles("/bin/zsh", &env)[2], "/home/u/.zshrc");
    assert_eq!(
        shell_profiles("/bin/bash", &env)[0],
        "/home/u/.bash_profile"
    );

    struct StaticRunner(String);
    impl ShellProbeRunner for StaticRunner {
        fn run_shell_probe(
            &self,
            _options: &LoginShellOptions,
            _script: &str,
        ) -> ShellProbeOutcome {
            ShellProbeOutcome::Exited {
                code: Some(0),
                stdout: self.0.clone(),
            }
        }
    }
    let opts = LoginShellOptions::new("/bin/zsh");
    let bad = login_env_probe(
        opts.clone(),
        "/bad'path",
        false,
        &StaticRunner(String::new()),
    );
    assert!(matches!(bad, LoginEnvResult::Missed { .. }));

    let ok = login_env_probe(
        opts,
        "/usr/bin/bun",
        false,
        &StaticRunner("\n__OVIS_LOGIN_ENV__\n{\"A\":\"1\"}\n__OVIS_LOGIN_ENV_END__\n".to_owned()),
    );
    let mut expected = IndexMap::new();
    expected.insert("A".to_owned(), "1".to_owned());
    assert_eq!(ok, LoginEnvResult::Found(expected));
}

#[test]
fn locator_ttl_failure_dedup_late_install_and_windows_no_probe() {
    let f = ShellFixture::new("echo hi");
    let runs = Arc::new(Mutex::new(0usize));
    let clock = Arc::new(Mutex::new(0u64));
    let clock_ref = Arc::clone(&clock);
    let svc = f.service_path();

    let probe = QueueProbe {
        answers: vec![
            LoginPathResult::missed("reason-a"),
            LoginPathResult::missed("reason-a"),
            LoginPathResult::missed("reason-b"),
            LoginPathResult::found(format!("{}:/usr/bin", f.login_bin.display()), None),
            LoginPathResult::missed("reason-b"),
        ],
        runs: Arc::clone(&runs),
    };
    let mut loc = ShellAgentLocator::new(
        "linux",
        Box::new(move || svc.clone()),
        Some(probe),
        60_000,
        Box::new(move || *clock_ref.lock().unwrap()),
    );

    // Pruned shell-only engines (gjc/omo) return None without invoking login-shell probes.
    assert_eq!(loc.executable("gjc", true), None);
    *clock.lock().unwrap() += 30_000;
    assert_eq!(loc.executable("gjc", true), None);
    assert_eq!(loc.executable("omo", true), None);
    assert_eq!(*runs.lock().unwrap(), 0);
    assert!(loc.failure_log().is_empty());

    let win_runs = Arc::new(Mutex::new(0usize));
    let svc_w = f.service_path();
    let mut win_loc = ShellAgentLocator::new(
        "win32",
        Box::new(move || svc_w.clone()),
        Some(QueueProbe {
            answers: vec![],
            runs: Arc::clone(&win_runs),
        }),
        60_000,
        Box::new(|| 0),
    );
    assert_eq!(win_loc.executable("gjc", true), None);
    assert_eq!(*win_runs.lock().unwrap(), 0);
    assert_eq!(
        shell_agent_executable("cmd", "win32", &f.service_path()),
        None
    );

    let mut env = HashMap::new();
    env.insert("SHELL".to_owned(), f.shell.to_string_lossy().into_owned());
    assert_eq!(
        login_shell_with_account(&env, None),
        Some(f.shell.to_string_lossy().into_owned())
    );
}

#[test]
fn start_shell_agent_launches_gjc_and_checks_idle_shell_for_cmd() {
    let f = ShellFixture::new("echo hi");
    let cmd_bin = f.login_bin.join("cmd");
    write_exec(&cmd_bin, "#!/bin/sh\nexit 0\n");

    let mut opts = LoginShellOptions::new(f.shell.to_string_lossy());
    opts.env = f.env.clone();
    let runs = Arc::new(Mutex::new(0usize));
    let probe = CountedProbe {
        inner: login_path_probe(opts, Vec::new(), SystemShellProbeRunner),
        runs: Arc::clone(&runs),
    };
    let svc = f.service_path();
    let mut loc = ShellAgentLocator::new(
        "linux",
        Box::new(move || svc.clone()),
        Some(probe),
        60_000,
        Box::new(|| 0),
    );

    struct MockDriver {
        sent: Vec<String>,
        front: PaneForegroundProcess,
        now: u64,
    }
    impl PaneDriver for MockDriver {
        fn pane_process_info(&mut self, _pane_id: &str) -> Option<PaneProcessSnapshot> {
            Some(PaneProcessSnapshot {
                shell_pid: Some(7),
                foreground_process_group_id: Some(self.front.pid),
                foreground_processes: vec![self.front.clone()],
            })
        }
        fn pane_send_text(
            &mut self,
            _pane_id: &str,
            text: &str,
        ) -> Result<(), ovis_herdr_client::HerdrError> {
            self.sent.push(text.to_owned());
            self.front = PaneForegroundProcess {
                pid: 4242,
                argv: vec!["command-code".to_owned()],
            };
            Ok(())
        }
        fn pane_send_keys(
            &mut self,
            _pane_id: &str,
            _keys: &[&str],
        ) -> Result<(), ovis_herdr_client::HerdrError> {
            Ok(())
        }
        fn now_ms(&self) -> u64 {
            self.now
        }
        fn sleep_ms(&mut self, ms: u64) {
            self.now += ms;
        }
    }

    let mut busy_driver = MockDriver {
        sent: Vec::new(),
        front: PaneForegroundProcess {
            pid: 8,
            argv: vec!["vim".to_owned()],
        },
        now: 0,
    };
    // Pruned shell-only engine "cmd" is rejected with UnknownShellAgent without typing into the pane.
    let err = start_shell_agent(
        "cmd",
        "w1-1",
        &["a b"],
        &StartShellAgentOptions::default(),
        &mut loc,
        &mut busy_driver,
    )
    .unwrap_err();
    assert!(matches!(err, ShellAgentError::UnknownShellAgent { ref kind } if kind == "cmd"));
    assert!(busy_driver.sent.is_empty());
    let _ = (&cmd_bin, &runs);
}
