//! 1:1 Rust port of Ovis `v0.5.16` `server/agent-launch.test.ts` (22 tests).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use ovis_agent_rules::capabilities::{
    RuntimeCapabilities, herdr_capabilities, herdr_core_capabilities,
};
use ovis_herdr_client::{AgentStartOptions, PaneInfo, SessionSnapshot};
use ovis_herdr_env::env_traits::{FixedClock, Platform};
use ovis_launch_process_utils::agent_launch::{
    AgentLaunchContext, AgentLaunchOptions, AgentLaunchRequest, AgentLaunchResult, AgentProbeInfo,
    ApprovalHubHooks, BrowserToolsManager, CodexLauncherHooks, FailureWorder,
    HerdrLaunchClient, ShellAgentStarter, agent_fault, agent_launch,     is_supported_engine,
};
use ovis_launch_process_utils::error::{LaunchProcessError, RequestFault};
use ovis_launch_process_utils::launched_agents::LaunchedAgents;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const PANE: &str = "agent-launch-test-pane";
const ULTRACODE: &str = r#"{"ultracode":true}"#;

#[derive(Default)]
struct RecordingHerdr {
    starts: Vec<AgentStartOptions>,
    pane_cwd: Option<String>,
    snapshot_agents: Vec<String>,
    fail_with: Option<LaunchProcessError>,
}

impl HerdrLaunchClient for RecordingHerdr {
    fn agent_start(&mut self, options: AgentStartOptions) -> Result<(), LaunchProcessError> {
        if let Some(err) = self.fail_with.take() {
            return Err(err);
        }
        self.starts.push(options);
        Ok(())
    }

    fn pane_get(&self, pane_id: &str) -> Result<PaneInfo, LaunchProcessError> {
        let mut extra = Map::new();
        if let Some(cwd) = &self.pane_cwd {
            extra.insert("cwd".to_string(), Value::String(cwd.clone()));
        }
        Ok(PaneInfo {
            pane_id: pane_id.to_string(),
            tab_id: "w1:t1".to_string(),
            workspace_id: "w1".to_string(),
            terminal_id: pane_id.to_string(),
            agent_status: "idle".to_string(),
            focused: true,
            revision: 0,
            label: None,
            scroll: None,
            extra,
        })
    }

    fn session_snapshot(&self) -> Result<SessionSnapshot, LaunchProcessError> {
        let agents: Vec<Value> = self
            .snapshot_agents
            .iter()
            .map(|name| {
                json!({
                    "name": name,
                    "pane_id": "",
                    "tab_id": "",
                    "workspace_id": ""
                })
            })
            .collect();
        Ok(serde_json::from_value(json!({
            "workspaces": [],
            "tabs": [],
            "panes": [],
            "agents": agents
        }))?)
    }
}

type ShellCall = (
    String,
    String,
    Option<Vec<String>>,
    BTreeMap<String, String>,
);
type StartHook = Box<dyn FnMut(&str, Option<&[String]>)>;

struct RecordingShell {
    shell_kinds: Vec<String>,
    executables: HashMap<String, String>,
    calls: Vec<ShellCall>,
    next_result: Option<Result<Option<u32>, LaunchProcessError>>,
    on_start: Option<StartHook>,
}

impl Default for RecordingShell {
    fn default() -> Self {
        Self {
            shell_kinds: vec![
                "omo".to_string(),
                "cmd".to_string(),
                "dsh-tui".to_string(),
                "gjc".to_string(),
            ],
            executables: HashMap::new(),
            calls: Vec::new(),
            next_result: None,
            on_start: None,
        }
    }
}

impl ShellAgentStarter for RecordingShell {
    fn is_shell_agent_kind(&self, kind: &str) -> bool {
        self.shell_kinds.iter().any(|k| k == kind)
    }

    fn executable(&self, kind: &str, _platform: Platform) -> Option<String> {
        self.executables.get(kind).cloned()
    }

    fn start_shell_agent(
        &mut self,
        kind: &str,
        pane_id: &str,
        args: Option<&[String]>,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<u32>, LaunchProcessError> {
        if let Some(cb) = self.on_start.as_deref_mut() {
            cb(kind, args);
        }
        self.calls.push((
            kind.to_string(),
            pane_id.to_string(),
            args.map(|a| a.to_vec()),
            env.clone(),
        ));
        match self.next_result.take() {
            Some(res) => res,
            None => Ok(None),
        }
    }
}

struct StubApprovals {
    handled: Vec<String>,
    asked: Vec<String>,
    folders: Vec<Option<String>>,
    probe_version: Option<String>,
    probe_executable: Option<String>,
    hook_cmd: Option<String>,
    cmd_mod_path: Option<String>,
    forgotten: Vec<String>,
}

impl StubApprovals {
    fn new(handled: &[&str], version: Option<&str>) -> Self {
        Self {
            handled: handled.iter().map(|s| (*s).to_string()).collect(),
            asked: Vec::new(),
            folders: Vec::new(),
            probe_version: version.map(str::to_string),
            probe_executable: None,
            hook_cmd: None,
            cmd_mod_path: None,
            forgotten: Vec::new(),
        }
    }
}

impl ApprovalHubHooks for StubApprovals {
    fn handles(&self, kind: &str) -> bool {
        self.handled.iter().any(|k| k == kind)
    }

    fn probe(&mut self, kind: &str) -> Option<AgentProbeInfo> {
        self.asked.push(kind.to_string());
        Some(AgentProbeInfo {
            version: self.probe_version.clone(),
            executable: self.probe_executable.clone(),
        })
    }

    fn launch_args(
        &mut self,
        kind: &str,
        _pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
        cwd: Option<&str>,
    ) -> Option<Vec<String>> {
        self.folders.push(cwd.map(str::to_string));
        if kind == "cmd" {
            if let (Some(mod_path), Some(_)) = (&self.cmd_mod_path, version) {
                let mut out = vec!["--mod".to_string(), mod_path.clone()];
                if let Some(a) = args {
                    out.extend_from_slice(a);
                }
                return Some(out);
            }
            return args.map(|a| a.to_vec());
        }
        let mut out = args.map(|a| a.to_vec()).unwrap_or_default();
        if let Some(hook) = &self.hook_cmd
            && version == self.probe_version.as_deref()
        {
            out.push("--hook".to_string());
            out.push(hook.clone());
        }
        Some(out)
    }

    fn cmd_launcher(
        &mut self,
        mod_path: &str,
        cmd_path: &str,
        _plain: &[String],
    ) -> Option<String> {
        Some(format!("launcher:{cmd_path}:{mod_path}"))
    }

    fn forget(&mut self, pane_id: &str) {
        self.forgotten.push(pane_id.to_string());
    }
}

#[derive(Default)]
struct StubCodex {
    launches: Vec<(String, Option<Vec<String>>, Option<String>)>,
    abandoned: Vec<String>,
    program: String,
}

impl CodexLauncherHooks for StubCodex {
    fn launch(
        &mut self,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
    ) -> Option<String> {
        self.launches.push((
            pane_id.to_string(),
            args.map(|a| a.to_vec()),
            version.map(str::to_string),
        ));
        Some(self.program.clone())
    }

    fn abandon(&mut self, pane_id: &str, program: &str) {
        self.abandoned.push(format!("{pane_id} {program}"));
    }
}

struct StubWorder;
impl FailureWorder for StubWorder {
    fn word_herdr_failure(&self, _err: &LaunchProcessError) -> Option<RequestFault> {
        Some(RequestFault::new("worded", "the view's words"))
    }
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn default_ctx<'a>(
    caps: RuntimeCapabilities,
    clock: &'a FixedClock,
    herdr: &'a mut RecordingHerdr,
    launched: &'a mut LaunchedAgents,
) -> AgentLaunchContext<'a> {
    AgentLaunchContext {
        capabilities: caps,
        remote_machine: false,
        clock,
        herdr,
        shell: None,
        approvals: None,
        codex: None,
        aliases: BTreeMap::new(),
        browser_tools: None,
        launched_agents: launched,
        failure_worder: None,
        command_runner: None,
        harness_tool: None,
        on_launched_pid: None,
        on_restore_warning: None,
    }
}

// 1. "starts Claude Code on Windows with its inline JSON --settings as a file's path"
#[test]
fn starts_claude_code_on_windows_with_inline_json_settings_as_file_path() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("claude-settings");
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut launched = LaunchedAgents::new();
    let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
    let args = svec(&["--effort", "medium", "--settings", ULTRACODE]);
    let req = AgentLaunchRequest {
        kind: "claude".to_string(),
        name: Some("claude-launch-test".to_string()),
        args: Some(args.clone()),
    };
    let opts = AgentLaunchOptions {
        platform: Platform::Win32,
        settings_dir: Some(dir.clone()),
        home: None,
    };
    let res = agent_launch(PANE, &req, &opts, &mut ctx);
    assert_eq!(res, AgentLaunchResult::started());
    assert_eq!(herdr.starts.len(), 1);
    let started = &herdr.starts[0];
    assert_eq!(started.name, "claude-launch-test");
    assert_eq!(started.kind, "claude");
    assert_eq!(started.pane_id, PANE);
    let started_args = started.args.as_ref().unwrap();
    assert_eq!(&started_args[0..3], &["--effort", "medium", "--settings"]);
    let settings_path = Path::new(&started_args[3]);
    assert_eq!(settings_path.parent().unwrap(), dir.as_path());
    assert_eq!(fs::read_to_string(settings_path).unwrap(), ULTRACODE);
    // original args unchanged
    assert_eq!(args, svec(&["--effort", "medium", "--settings", ULTRACODE]));
}

// 2. "hands the args on as they came off Windows, and another agent's on Windows"
#[test]
fn hands_args_on_as_they_came_off_windows_and_another_agents_on_windows() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("claude-settings");
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut launched = LaunchedAgents::new();

    let claude_args = svec(&["--effort", "medium", "--settings", ULTRACODE]);
    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        let req = AgentLaunchRequest {
            kind: "claude".to_string(),
            name: Some("claude-launch-test".to_string()),
            args: Some(claude_args.clone()),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            settings_dir: Some(dir.clone()),
            home: None,
        };
        assert_eq!(
            agent_launch(PANE, &req, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }
    assert_eq!(herdr.starts[0].args.as_ref().unwrap(), &claude_args);

    herdr.starts.clear();
    let codex_args = svec(&["--settings", ULTRACODE]);
    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        let req = AgentLaunchRequest {
            kind: "codex".to_string(),
            name: Some("codex-launch-test".to_string()),
            args: Some(codex_args.clone()),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Win32,
            settings_dir: Some(dir.clone()),
            home: None,
        };
        assert_eq!(
            agent_launch(PANE, &req, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }
    assert_eq!(herdr.starts[0].args.as_ref().unwrap(), &codex_args);
    assert!(!dir.exists());
}

// 3. "gives a shell-started agent its hook from the approval hub as one herdr starts, at the version read"
#[test]
fn gives_shell_started_agent_its_hook_from_approval_hub() {
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut shell = RecordingShell::default();
    let mut approvals = StubApprovals::new(&["omo", "hooked"], Some("1.0.0"));
    approvals.hook_cmd = Some("relay".to_string());
    let mut launched = LaunchedAgents::new();

    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.shell = Some(&mut shell);
        ctx.approvals = Some(&mut approvals);

        let req_omo = AgentLaunchRequest {
            kind: "omo".to_string(),
            name: None,
            args: Some(svec(&["--x"])),
        };
        assert_eq!(
            agent_launch(PANE, &req_omo, &AgentLaunchOptions::default(), &mut ctx),
            AgentLaunchResult::started()
        );
        let req_hooked = AgentLaunchRequest {
            kind: "hooked".to_string(),
            name: Some("hooked-launch-test".to_string()),
            args: Some(svec(&["--y"])),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            settings_dir: None,
            home: None,
        };
        assert_eq!(
            agent_launch(PANE, &req_hooked, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }

    assert_eq!(shell.calls[0].2, Some(svec(&["--x", "--hook", "relay"])));
    assert_eq!(
        herdr.starts[0].args,
        Some(svec(&["--y", "--hook", "relay"]))
    );
    assert_eq!(approvals.asked, svec(&["omo", "hooked"]));
}

// 4. "hands a Claude's hook the folder herdr says its pane is in"
#[test]
fn hands_claude_hook_the_folder_herdr_says_its_pane_is_in() {
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr {
        pane_cwd: Some("/work/project".to_string()),
        ..Default::default()
    };
    let mut approvals = StubApprovals::new(&["claude"], Some("2.1.330"));
    let mut launched = LaunchedAgents::new();

    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.approvals = Some(&mut approvals);
        let req = AgentLaunchRequest {
            kind: "claude".to_string(),
            name: Some("claude-launch-test".to_string()),
            args: Some(Vec::new()),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            settings_dir: None,
            home: None,
        };
        assert_eq!(
            agent_launch(PANE, &req, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }
    assert_eq!(approvals.folders, vec![Some("/work/project".to_string())]);
}

// 6. "starts a Codex through its launcher where the runtime runs one, and drops the launcher of a start that failed"
#[test]
fn starts_codex_through_launcher_and_drops_on_failure() {
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut approvals = StubApprovals::new(&[], Some("0.171.0"));
    let mut codex = StubCodex {
        program: "/tmp/ovis-codex-x/launch".to_string(),
        ..Default::default()
    };
    let mut launched = LaunchedAgents::new();

    // Linux + herdr-core: launches with codex program
    {
        let mut ctx = default_ctx(herdr_core_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.approvals = Some(&mut approvals);
        ctx.codex = Some(&mut codex);
        let req = AgentLaunchRequest {
            kind: "codex".to_string(),
            name: Some("codex-launch-test".to_string()),
            args: Some(svec(&["--model", "m"])),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            ..Default::default()
        };
        assert_eq!(
            agent_launch(PANE, &req, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }
    assert_eq!(
        herdr.starts[0].program.as_deref(),
        Some("/tmp/ovis-codex-x/launch")
    );
    assert_eq!(codex.launches.len(), 1);
    assert_eq!(codex.launches[0].2.as_deref(), Some("0.171.0"));

    // Windows: no codex launcher
    herdr.starts.clear();
    {
        let mut ctx = default_ctx(herdr_core_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.approvals = Some(&mut approvals);
        ctx.codex = Some(&mut codex);
        let req = AgentLaunchRequest {
            kind: "codex".to_string(),
            name: Some("codex-launch-test".to_string()),
            args: Some(svec(&["--model", "m"])),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Win32,
            ..Default::default()
        };
        assert_eq!(
            agent_launch(PANE, &req, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }
    assert!(herdr.starts[0].program.is_none());

    // Failing start abandons the launcher
    herdr.fail_with = Some(LaunchProcessError::LaunchFailed {
        code: "agent_start_failed".to_string(),
        message: "no shell".to_string(),
    });
    {
        let mut ctx = default_ctx(herdr_core_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.approvals = Some(&mut approvals);
        ctx.codex = Some(&mut codex);
        let req = AgentLaunchRequest {
            kind: "codex".to_string(),
            name: Some("codex-1".to_string()),
            args: Some(Vec::new()),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            ..Default::default()
        };
        assert!(!agent_launch(PANE, &req, &opts, &mut ctx).is_started());
    }
    assert_eq!(
        codex.abandoned,
        vec![format!("{PANE} /tmp/ovis-codex-x/launch")]
    );

    // On herdr (launcher=false): no codex launcher
    herdr.starts.clear();
    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.approvals = Some(&mut approvals);
        ctx.codex = Some(&mut codex);
        let req = AgentLaunchRequest {
            kind: "codex".to_string(),
            name: Some("codex-launch-test".to_string()),
            args: Some(svec(&["--model", "m"])),
        };
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            ..Default::default()
        };
        assert_eq!(
            agent_launch(PANE, &req, &opts, &mut ctx),
            AgentLaunchResult::started()
        );
    }
    assert!(herdr.starts[0].program.is_none());
    assert_eq!(codex.launches.len(), 2);
}

// 7. "starts an agent only an alias names by that file with its args where the runtime quotes the name, and by name on herdr (#3727)"
#[test]
fn starts_aliased_agent_by_file_on_herdr_core_and_by_name_on_herdr() {
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut codex = StubCodex {
        program: "/tmp/ovis-codex-x/launch".to_string(),
        ..Default::default()
    };
    let mut launched = LaunchedAgents::new();
    let mut aliases = BTreeMap::new();
    aliases.insert("claude".to_string(), "/home/me/bin/claude".to_string());
    aliases.insert("codex".to_string(), "/home/me/bin/codex".to_string());

    {
        let mut ctx = default_ctx(herdr_core_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.aliases = aliases.clone();
        ctx.codex = Some(&mut codex);

        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            ..Default::default()
        };
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("c1".to_string()),
                    args: Some(svec(&["--model", "m"])),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "codex".to_string(),
                    name: Some("c2".to_string()),
                    args: Some(svec(&["--model", "m"])),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "gemini".to_string(),
                    name: Some("g1".to_string()),
                    args: Some(Vec::new()),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
    }

    assert_eq!(
        herdr.starts[0].agent_program.as_deref(),
        Some("/home/me/bin/claude")
    );
    assert_eq!(
        herdr.starts[1].agent_program.as_deref(),
        Some("/home/me/bin/codex")
    );
    assert!(herdr.starts[1].program.is_none());
    assert!(codex.launches.is_empty());
    assert!(herdr.starts[2].agent_program.is_none());

    // On herdr (launcher=false): agent_program is None
    herdr.starts.clear();
    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.aliases = aliases;
        let opts = AgentLaunchOptions {
            platform: Platform::Linux,
            ..Default::default()
        };
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("c3".to_string()),
                    args: Some(Vec::new()),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
    }
    assert!(herdr.starts[0].agent_program.is_none());
}

// 16. "refuses a shell-started agent on another machine of the core, typing nothing into its shell"
#[test]
fn refuses_shell_started_agent_on_another_machine_of_the_core() {
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut shell = RecordingShell::default();
    let mut launched = LaunchedAgents::new();
    {
        let mut ctx = default_ctx(herdr_core_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.remote_machine = true;
        ctx.shell = Some(&mut shell);
        let res = agent_launch(
            PANE,
            &AgentLaunchRequest {
                kind: "gjc".to_string(),
                name: None,
                args: None,
            },
            &AgentLaunchOptions::default(),
            &mut ctx,
        );
        match res {
            AgentLaunchResult::Failed { error, .. } => assert_eq!(error.code, "other_machine"),
            AgentLaunchResult::Started { .. } => panic!("expected other_machine error"),
        }
    }
    assert!(shell.calls.is_empty());
}

// 17. "gives Claude Code the config file the PC wrote, and Codex its settings before the prompt"
#[test]
fn browser_tool_gives_claude_config_file_and_codex_settings_before_prompt() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("browser-tools");
    let mut bt = BrowserToolsManager::new(
        json!({ "claude": "chrome-devtools", "codex": "playwright" }),
        &dir,
        None,
    );
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut launched = LaunchedAgents::new();
    let opts = AgentLaunchOptions {
        platform: Platform::Linux,
        ..Default::default()
    };

    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.browser_tools = Some(&mut bt);
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("claude-tool-test".to_string()),
                    args: Some(svec(&["--effort", "high"])),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "codex".to_string(),
                    name: Some("codex-tool-test".to_string()),
                    args: Some(svec(&["--", "hello"])),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
    }

    let claude_args = herdr.starts[0].args.as_ref().unwrap();
    let expected_file = dir.join("claude-chrome-devtools.json");
    assert_eq!(
        claude_args,
        &svec(&[
            "--effort",
            "high",
            "--mcp-config",
            expected_file.to_str().unwrap()
        ])
    );
    let cfg: Value = serde_json::from_str(&fs::read_to_string(&expected_file).unwrap()).unwrap();
    assert_eq!(
        cfg["mcpServers"]["ovis-browser"]["args"],
        json!(["-y", "chrome-devtools-mcp@1.13.0", "--isolated"])
    );

    let codex_args = herdr.starts[1].args.as_ref().unwrap();
    assert_eq!(codex_args[0], "-c");
    assert_eq!(&codex_args[codex_args.len() - 2..], &["--", "hello"]);
    assert!(codex_args.join(" ").contains("@playwright/mcp@0.0.86"));
}

// 18. "replaces a link left at the config file's name instead of writing through it"
#[cfg(unix)]
#[test]
fn browser_tool_replaces_symlink_instead_of_writing_through_it() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("browser-tools");
    fs::create_dir_all(&dir).unwrap();
    let target = tmp.path().join("agent-own-settings.json");
    fs::write(&target, r#"{"own":true}"#).unwrap();
    let link = dir.join("claude-playwright.json");
    symlink(&target, &link).unwrap();

    let mut bt = BrowserToolsManager::new(json!({ "claude": "playwright" }), &dir, None);
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut launched = LaunchedAgents::new();
    let opts = AgentLaunchOptions {
        platform: Platform::Linux,
        ..Default::default()
    };

    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.browser_tools = Some(&mut bt);
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("claude-tool-test".to_string()),
                    args: None,
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
    }

    assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"own":true}"#);
    assert!(
        !fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

// 19. "adds nothing to an agent with none chosen, nor to one that takes none"
#[test]
fn browser_tool_adds_nothing_when_none_chosen_or_not_supported() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("browser-tools");
    let mut bt = BrowserToolsManager::new(
        json!({ "codex": "playwright", "grok": "playwright" }),
        &dir,
        None,
    );
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut launched = LaunchedAgents::new();
    let opts = AgentLaunchOptions {
        platform: Platform::Linux,
        ..Default::default()
    };

    {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.browser_tools = Some(&mut bt);
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("c1".to_string()),
                    args: Some(svec(&["--effort", "high"])),
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("c2".to_string()),
                    args: None,
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "grok".to_string(),
                    name: Some("g1".to_string()),
                    args: None,
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
    }
    assert_eq!(herdr.starts[0].args, Some(svec(&["--effort", "high"])));
    assert_eq!(herdr.starts[1].args, None);
    assert_eq!(herdr.starts[2].args, None);
    assert!(!dir.exists());
}

// 20. "adds no file-borne tool to an agent another machine of the core starts"
#[test]
fn browser_tool_adds_no_file_borne_tool_on_remote_machine() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("browser-tools");
    let mut bt = BrowserToolsManager::new(
        json!({ "claude": "playwright", "copilot": "playwright" }),
        &dir,
        None,
    );
    let clock = FixedClock::new(1000);
    let mut herdr = RecordingHerdr::default();
    let mut launched = LaunchedAgents::new();
    let opts = AgentLaunchOptions {
        platform: Platform::Linux,
        ..Default::default()
    };

    {
        let mut ctx = default_ctx(herdr_core_capabilities(), &clock, &mut herdr, &mut launched);
        ctx.remote_machine = true;
        ctx.browser_tools = Some(&mut bt);
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "claude".to_string(),
                    name: Some("c1".to_string()),
                    args: None,
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
        assert_eq!(
            agent_launch(
                PANE,
                &AgentLaunchRequest {
                    kind: "copilot".to_string(),
                    name: Some("cp1".to_string()),
                    args: None,
                },
                &opts,
                &mut ctx
            ),
            AgentLaunchResult::started()
        );
    }
    assert_eq!(herdr.starts[0].args, None);
    assert_eq!(herdr.starts[1].args, None);
    assert!(!dir.exists());
}

// 21. "a failed agent start's answer: is worded by the request's view of failed herdr calls, and answers as before without one"
#[test]
fn failed_agent_start_is_worded_by_view_or_keeps_herdr_code() {
    let clock = FixedClock::new(1000);
    let mut launched = LaunchedAgents::new();

    let mut herdr1 = RecordingHerdr {
        fail_with: Some(LaunchProcessError::Herdr {
            code: "agent_name_taken".to_string(),
            message: "herdr's own words".to_string(),
        }),
        ..Default::default()
    };
    let req = AgentLaunchRequest {
        kind: "claude".to_string(),
        name: Some("claude-view-test".to_string()),
        args: None,
    };
    let plain = {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr1, &mut launched);
        agent_launch(PANE, &req, &AgentLaunchOptions::default(), &mut ctx)
    };
    assert_eq!(
        plain,
        AgentLaunchResult::failed(RequestFault::new("agent_name_taken", "herdr's own words"))
    );

    let mut herdr2 = RecordingHerdr {
        fail_with: Some(LaunchProcessError::Herdr {
            code: "agent_name_taken".to_string(),
            message: "herdr's own words".to_string(),
        }),
        ..Default::default()
    };
    let worder = StubWorder;
    let worded = {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr2, &mut launched);
        ctx.failure_worder = Some(&worder);
        agent_launch(PANE, &req, &AgentLaunchOptions::default(), &mut ctx)
    };
    assert_eq!(
        worded,
        AgentLaunchResult::failed(RequestFault::new("worded", "the view's words"))
    );
}

// 22. "an agent start that failed in the bridge: keeps agent_start_failed in the view's sentence, and its own words without a view"
#[test]
fn bridge_failure_keeps_agent_start_failed_code_with_view_message() {
    let clock = FixedClock::new(1000);
    let mut launched = LaunchedAgents::new();
    let req = AgentLaunchRequest {
        kind: "claude".to_string(),
        name: Some("claude-type-test".to_string()),
        args: None,
    };

    let mut herdr1 = RecordingHerdr {
        fail_with: Some(LaunchProcessError::LaunchFailed {
            code: "agent_start_failed".to_string(),
            message: "a fault of the bridge's own".to_string(),
        }),
        ..Default::default()
    };
    let plain = {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr1, &mut launched);
        agent_launch(PANE, &req, &AgentLaunchOptions::default(), &mut ctx)
    };

    let mut herdr2 = RecordingHerdr {
        fail_with: Some(LaunchProcessError::LaunchFailed {
            code: "agent_start_failed".to_string(),
            message: "a fault of the bridge's own".to_string(),
        }),
        ..Default::default()
    };
    let worder = StubWorder;
    let worded = {
        let mut ctx = default_ctx(herdr_capabilities(), &clock, &mut herdr2, &mut launched);
        ctx.failure_worder = Some(&worder);
        agent_launch(PANE, &req, &AgentLaunchOptions::default(), &mut ctx)
    };

    assert_eq!(
        plain,
        AgentLaunchResult::failed(RequestFault::new(
            "agent_start_failed",
            "a fault of the bridge's own"
        ))
    );
    assert_eq!(
        worded,
        AgentLaunchResult::failed(RequestFault::new("agent_start_failed", "the view's words"))
    );
}

// Extra 9-engine allowlist & payload validation checks
#[test]
fn nine_engine_pruning_and_agent_fault_validation() {
    for engine in [
        "agy", "claude", "codex", "copilot", "devin", "gemini", "grok", "kimi", "muse", "omp",
        "opencode", "pi", "zcode",
    ] {
        assert!(is_supported_engine(engine));
    }
    assert!(!is_supported_engine("dsh-tui"));
    assert!(!is_supported_engine("hermes"));

    assert_eq!(agent_fault(None), None);
    assert!(agent_fault(Some(&json!({}))).is_some());
    assert!(
        agent_fault(Some(
            &json!({ "kind": "claude", "args": ["--mcp-config", "/tmp/a.json"] })
        ))
        .is_some()
    );
    assert!(
        agent_fault(Some(
            &json!({ "kind": "codex", "args": ["-c", "mcp_servers.foo=1"] })
        ))
        .is_some()
    );
    assert_eq!(
        agent_fault(Some(
            &json!({ "kind": "codex", "args": ["-c", "model_reasoning_effort=\"high\"", "--", "hello"] })
        )),
        None
    );
    // Non-9-engine kind falls back generically (only control chars rejected)
    assert_eq!(
        agent_fault(Some(
            &json!({ "kind": "custom-agent", "args": ["--effort", "anything"] })
        )),
        None
    );
    assert!(
        agent_fault(Some(
            &json!({ "kind": "custom-agent", "args": ["bad\narg"] })
        ))
        .is_some()
    );
    let _ = PathBuf::from("/tmp");
}
