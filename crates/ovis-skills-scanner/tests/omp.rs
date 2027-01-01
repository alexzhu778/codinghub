//! 1:1 port of `work/ovis/server/skills/omp.test.ts`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use ovis_skills_scanner::omp;
use ovis_skills_scanner::types::{
    CommandForm, CommandFormMatch, CommandInteraction, CommandOrigin, CommandSource,
    CommandVisibility, PinVersion, ProcessRoots, SlashCommand, pane_commands,
};

fn put(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    cwd: PathBuf,
    agent: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let repo = home.join("repo");
        let cwd = repo.join("packages").join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let agent = home.join(".omp").join("agent");
        Self {
            _dir: dir,
            home,
            repo,
            cwd,
            agent,
        }
    }

    fn skill(&self, root: &Path, name: &str, extra: &str, desc: &str) {
        put(
            &root.join(name).join("SKILL.md"),
            &format!("---\nname: {name}\ndescription: {desc}\n{extra}---\nInstructions.\n"),
        );
    }

    fn skill_default(&self, root: &Path, name: &str) {
        self.skill(root, name, "", "A skill. More detail.");
    }

    fn commands(&self, env: &[&str]) -> Vec<SlashCommand> {
        let roots = ProcessRoots {
            environ: Some(env.iter().map(|s| (*s).to_string()).collect()),
            ..Default::default()
        };
        let cwd_s = self.cwd.to_string_lossy().into_owned();
        let home_s = self.home.to_string_lossy().into_owned();
        pane_commands(Some("omp"), Some(&cwd_s), &home_s, roots, None, None)
    }
}

// 1. skips dangling and directory .md links instead of failing the menu
#[test]
fn skips_dangling_and_directory_md_links_instead_of_failing_the_menu() {
    let f = Fixture::new();
    put(&f.agent.join("commands/real.md"), "Real command");
    symlink(f.home.join("gone.md"), f.agent.join("commands/dangling.md")).unwrap();
    symlink(f.agent.join("commands"), f.agent.join("commands/folder.md")).unwrap();
    symlink(f.home.join("gone.md"), f.agent.join("prompts-dangling.md")).unwrap();
    fs::create_dir_all(f.agent.join("prompts")).unwrap();
    symlink(f.home.join("gone.md"), f.agent.join("prompts/dangling.md")).unwrap();
    let names: Vec<String> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .map(|r| r.name)
        .collect();
    assert!(names.contains(&"real".to_string()));
    assert!(!names.iter().any(|n| n == "dangling" || n == "folder"));
}

// 2. uses provider priority, ancestor boundaries and first names with realpath deduplication
#[test]
fn uses_provider_priority_ancestor_boundaries_and_first_names_with_realpath_deduplication() {
    let f = Fixture::new();
    f.skill_default(&f.cwd.join(".omp/skills"), "collision");
    f.skill_default(&f.repo.join(".omp/skills"), "ancestor");
    f.skill_default(&f.agent.join("skills"), "collision");
    f.skill_default(&f.home.join(".claude/skills"), "collision");
    f.skill_default(&f.home.join(".claude/skills"), "claude-user");
    f.skill_default(&f.repo.join(".agents/skills"), "agents-project");
    f.skill_default(&f.home.join(".agent/skills"), "agents-user");
    f.skill_default(&f.home.join(".codex/skills"), "codex-user");
    f.skill_default(&f.cwd.join(".opencode/skills"), "opencode-project");
    f.skill_default(&f.home.join(".config/opencode/skills"), "opencode-user");
    f.skill_default(&f.cwd.join(".github/skills"), "github-project");
    f.skill_default(&f.agent.join("managed-skills"), "managed");
    f.skill_default(&f.home.join(".omp/skills"), "outside-repo");
    f.skill_default(&f.agent.join("skills"), ".hidden");
    f.skill(
        &f.agent.join("skills"),
        "disabled",
        "enabled: false\n",
        "A skill. More detail.",
    );
    f.skill(&f.agent.join("skills"), "missing", "", "\"\"");
    f.skill_default(&f.agent.join("skills/group/deep"), "nested");
    put(
        &f.agent.join("skills/loose.md"),
        "---\ndescription: Loose\n---\n",
    );
    symlink(
        f.cwd.join(".omp/skills/collision"),
        f.agent.join("skills/linked"),
    )
    .unwrap();
    let skills: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .collect();
    let mut actual: Vec<&str> = skills.iter().map(|r| r.name.as_str()).collect();
    actual.sort();
    let mut expected: Vec<String> = [
        "agents-project",
        "agents-user",
        "ancestor",
        "claude-user",
        "codex-user",
        "collision",
        "github-project",
        "managed",
        "opencode-project",
        "opencode-user",
    ]
    .iter()
    .map(|n| format!("skill:{n}"))
    .collect();
    expected.sort();
    assert_eq!(actual, expected);
    assert_eq!(
        skills
            .iter()
            .find(|r| r.name == "skill:collision")
            .unwrap()
            .origin,
        Some(CommandOrigin::Project)
    );
    assert_eq!(
        skills
            .iter()
            .find(|r| r.name == "skill:claude-user")
            .unwrap()
            .origin,
        Some(CommandOrigin::User)
    );
}

// 3. honors skill source toggles, include and ignore globs, and custom overrides
#[test]
fn honors_skill_source_toggles_include_and_ignore_globs_and_custom_overrides() {
    let f = Fixture::new();
    f.skill_default(&f.agent.join("skills"), "native");
    f.skill_default(&f.home.join(".claude/skills"), "shared");
    f.skill_default(&f.home.join(".agents/skills"), "agent-user");
    f.skill_default(&f.repo.join(".agents/skills"), "agent-project");
    f.skill_default(&f.agent.join("managed-skills"), "managed");
    f.skill(&f.home.join("custom"), "shared", "", "Custom wins.");
    f.skill_default(&f.home.join("custom"), "ignored-one");
    put(
        &f.agent.join("config.yml"),
        "skills:\n  enablePiUser: false\n  enableAgentsUser: false\n  includeSkills: ['shared', 'managed', 'agent-*']\n  ignoredSkills: ['*-project', 'ignored-*']\n  customDirectories: ['~/custom']\n",
    );
    let rows: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .collect();
    let mut names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["skill:managed", "skill:shared"]);
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "skill:shared")
            .unwrap()
            .description,
        "Custom wins."
    );
}

// 4-5. does not register skill commands when enabled / enableSkillCommands is false
fn check_skill_disable_key(key: &str) {
    let f = Fixture::new();
    f.skill_default(&f.agent.join("skills"), "probe");
    put(
        &f.agent.join("config.yml"),
        &format!("skills:\n  {key}: false\n"),
    );
    put(&f.agent.join("commands/deploy.md"), "Deploy the app");
    let commands = f.commands(&[]);
    assert!(!commands.iter().any(|r| r.source == CommandSource::Skill));
    assert!(commands.iter().any(|r| r.name == "deploy"));
}

#[test]
fn does_not_register_skill_commands_when_enabled_is_false() {
    check_skill_disable_key("enabled");
}

#[test]
fn does_not_register_skill_commands_when_enable_skill_commands_is_false() {
    check_skill_disable_key("enableSkillCommands");
}

// 6. keeps managed skills when every third-party toggle is disabled
#[test]
fn keeps_managed_skills_when_every_third_party_toggle_is_disabled() {
    let f = Fixture::new();
    f.skill_default(&f.agent.join("managed-skills"), "managed");
    f.skill_default(&f.cwd.join(".github/skills"), "third-party");
    put(
        &f.agent.join("config.yml"),
        "skills:\n  enableCodexUser: false\n  enableClaudeUser: false\n  enableClaudeProject: false\n  enablePiUser: false\n  enablePiProject: false\n",
    );
    let names: Vec<String> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name)
        .collect();
    assert_eq!(names, vec!["skill:managed"]);
}

// 7. uses the pane environment for profiles and relocated agent and Claude roots
#[test]
fn uses_the_pane_environment_for_profiles_and_relocated_agent_and_claude_roots() {
    let f = Fixture::new();
    f.skill_default(&f.agent.join("skills"), "default");
    f.skill_default(&f.home.join(".omp/profiles/work/agent/skills"), "profile");
    f.skill_default(&f.home.join("moved/skills"), "moved");
    f.skill_default(&f.home.join("claude/skills"), "claude");
    let names = |env: &[&str]| -> Vec<String> {
        let mut out: Vec<String> = f
            .commands(env)
            .into_iter()
            .filter(|r| r.source == CommandSource::Skill)
            .map(|r| r.name)
            .collect();
        out.sort();
        out
    };
    assert_eq!(names(&["OMP_PROFILE=work"]), vec!["skill:profile"]);
    assert_eq!(names(&["PI_PROFILE=work"]), vec!["skill:profile"]);
    let pi_env = format!("PI_CODING_AGENT_DIR={}/moved", f.home.display());
    let claude_env = format!("CLAUDE_CONFIG_DIR={}/claude", f.home.display());
    assert_eq!(
        names(&[&pi_env, &claude_env]),
        vec!["skill:claude", "skill:moved"]
    );
}

// 8. falls back on malformed settings and applies the configured profile
#[test]
fn falls_back_on_malformed_settings_and_applies_the_configured_profile() {
    let f = Fixture::new();
    f.skill_default(&f.agent.join("skills"), "default");
    put(&f.agent.join("config.yml"), "skills: [broken");
    assert!(f.commands(&[]).iter().any(|r| r.name == "skill:default"));
    put(&f.agent.join("config.yml"), "profile: work\n");
    f.skill_default(&f.home.join(".omp/profiles/work/agent/skills"), "profile");
    let names: Vec<String> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name)
        .collect();
    assert_eq!(names, vec!["skill:profile"]);
}

// 9. loads configured and installed plugins, with active registry versions and origins
#[test]
fn loads_configured_and_installed_plugins_with_active_registry_versions_and_origins() {
    let f = Fixture::new();
    let extension = f.home.join("extension");
    put(
        &f.agent.join("config.yml"),
        &format!("extensions:\n  - {}\n", extension.display()),
    );
    f.skill_default(&extension.join("skills"), "extension");
    put(
        &extension.join("commands/plugin-command.md"),
        "Plugin command",
    );
    let cache = f.home.join(".claude/plugins/cache/market/pkg/1");
    f.skill_default(&cache.join("skills"), "market-skill");
    put(&cache.join("commands/check.md"), "Check changes");
    let disabled = f.home.join("disabled-plugin");
    f.skill_default(&disabled.join("skills"), "disabled-plugin");
    put(
        &f.home.join(".claude/plugins/installed_plugins.json"),
        &serde_json::json!({
            "version": 2,
            "plugins": {
                "pkg@market": [{ "installPath": cache.to_string_lossy(), "scope": "user" }],
                "disabled@market": [{ "installPath": disabled.to_string_lossy(), "enabled": false }]
            }
        })
        .to_string(),
    );
    let installed = f.home.join(".omp/plugins/node_modules/installed");
    put(
        &f.home.join(".omp/plugins/omp-plugins.lock.json"),
        &serde_json::json!({ "plugins": { "installed": { "enabled": true } } }).to_string(),
    );
    put(
        &installed.join("package.json"),
        &serde_json::json!({ "omp": {} }).to_string(),
    );
    f.skill_default(&installed.join("skills"), "installed");
    let rows = f.commands(&[]);
    let mut plugin_names: Vec<&str> = rows
        .iter()
        .filter(|r| r.origin == Some(CommandOrigin::Plugin))
        .map(|r| r.name.as_str())
        .collect();
    plugin_names.sort();
    assert_eq!(
        plugin_names,
        vec!["skill:extension", "skill:installed", "skill:market-skill"]
    );
    assert_eq!(
        rows.iter().find(|r| r.name == "pkg:check").unwrap().source,
        CommandSource::User
    );
    assert!(rows.iter().any(|r| r.name == "plugin-command"));
}

// 10. lists file commands and templates, reserves builtins and aliases, and preserves descriptions
#[test]
fn lists_file_commands_and_templates_reserves_builtins_and_aliases_and_preserves_descriptions() {
    let f = Fixture::new();
    put(
        &f.cwd.join(".omp/commands/deploy.md"),
        "---\ndescription: Deploy the app. Then check its health.\n---\nBody",
    );
    put(
        &f.agent.join("prompts/review-docs.md"),
        "---\ndescription: Review documentation. Explain the changes.\n---\nBody",
    );
    put(
        &f.agent.join("prompts/deploy.md"),
        "Hidden by the file command",
    );
    put(
        &f.agent.join("prompts/model.md"),
        "Hidden even though the model screen is excluded",
    );
    put(&f.agent.join("prompts/force:.md"), "Hidden alias");
    put(&f.agent.join("prompts/providers.md"), "Hidden setup alias");
    put(&f.agent.join("prompts/nested/deep.md"), "Deep prompt");
    put(&f.home.join(".agents/commands/team.md"), "Team command");
    put(
        &f.home.join(".codex/prompts/codex.md"),
        "---\nname: renamed\n---\nCodex prompt",
    );
    put(
        &f.cwd.join(".github/prompts/github.prompt.md"),
        "GitHub prompt",
    );
    let rows = f.commands(&[]);
    let deploy: Vec<_> = rows.iter().filter(|r| r.name == "deploy").collect();
    assert_eq!(deploy.len(), 1);
    assert_eq!(
        deploy[0].description,
        "Deploy the app. Then check its health."
    );
    assert_eq!(deploy[0].source, CommandSource::Project);
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "review-docs")
            .unwrap()
            .description,
        "Review documentation. Explain the changes. (user)"
    );
    assert_eq!(
        rows.iter().find(|r| r.name == "deep").unwrap().description,
        "Deep prompt (user:nested)"
    );
    assert!(rows.iter().any(|r| r.name == "team"));
    assert!(rows.iter().any(|r| r.name == "renamed"));
    assert!(rows.iter().any(|r| r.name == "github"));
    let reserved = [
        "help", "sessions", "model", "resume", "settings", "agents", "mcp", "plugins", "skills",
        "effort", "tree", "force:",
    ];
    assert!(
        !rows
            .iter()
            .any(|r| r.source != CommandSource::Builtin && reserved.contains(&r.name.as_str()))
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r.source == CommandSource::Builtin)
            .count(),
        88
    );
    assert!(!rows.iter().any(|r| r.name == "providers"));
}

// 11. validates portable plugin skills and rejects invalid or escaping components
#[test]
fn validates_portable_plugin_skills_and_rejects_invalid_or_escaping_components() {
    let f = Fixture::new();
    let plugin = f.home.join("portable");
    put(
        &f.agent.join("config.yml"),
        &format!("extensions:\n  - {}\n", plugin.display()),
    );
    put(
        &plugin.join("plugin.json"),
        &serde_json::json!({
            "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
            "name": "portable"
        })
        .to_string(),
    );
    f.skill_default(&plugin.join("skills"), "portable-skill");
    f.skill(
        &plugin.join("skills"),
        "invalid",
        "extra: true\n",
        "A skill. More detail.",
    );
    f.skill_default(&f.home.join("outside"), "escaping");
    symlink(
        f.home.join("outside/escaping"),
        plugin.join("skills/escaping"),
    )
    .unwrap();
    let commands = f.commands(&[]);
    let skill_names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(skill_names, vec!["skill:portable-skill"]);
    assert_eq!(
        commands
            .iter()
            .find(|r| r.name == "skill:portable-skill")
            .unwrap()
            .origin,
        Some(CommandOrigin::Plugin)
    );
}

// 12. honors command provider toggles, nested Claude aliases and gitignored files
#[test]
fn honors_command_provider_toggles_nested_claude_aliases_and_gitignored_files() {
    let f = Fixture::new();
    put(
        &f.home.join(".claude/commands/team/check.md"),
        "Check changes",
    );
    put(
        &f.cwd.join(".opencode/commands/hidden.md"),
        "Disabled command",
    );
    put(&f.cwd.join(".omp/commands/ignored.md"), "Ignored command");
    put(&f.repo.join(".gitignore"), "ignored.md\n");
    put(
        &f.agent.join("config.yml"),
        "commands:\n  enableOpencodeProject: false\n",
    );
    let names: Vec<String> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .map(|r| r.name)
        .collect();
    assert_eq!(names, vec!["check", "team:check"]);
}

const FORMER_EXCLUSIONS: &[&str] = &[
    "resume", "settings", "agents", "mcp", "plugins", "skills", "effort", "tree",
];

// 13. offers every former reserved-name exclusion as a terminal-bound builtin
#[test]
fn offers_every_former_reserved_name_exclusion_as_a_terminal_bound_builtin() {
    let src = omp::source();
    assert!(src.builtins.iter().any(|b| b == "model"));
    for name in FORMER_EXCLUSIONS {
        assert!(src.builtins.iter().any(|b| b == name));
        assert!(src.terminal_bound.iter().any(|b| b == name));
    }
}

// 14. lists the former exclusions with visibility terminal
#[test]
fn lists_the_former_exclusions_with_visibility_terminal() {
    let f = Fixture::new();
    let rows = f.commands(&[]);
    for name in FORMER_EXCLUSIONS {
        assert_eq!(
            rows.iter().find(|r| r.name == *name).unwrap().visibility,
            Some(CommandVisibility::Terminal)
        );
    }
}

// 15. marks handleTui-only commands and 18.5+ informational reports terminal
#[test]
fn marks_handle_tui_only_commands_and_18_5_plus_informational_reports_terminal() {
    let src = omp::source();
    for name in [
        "login",
        "logout",
        "new",
        "clear",
        "delete",
        "plan",
        "goal",
        "git",
        "hub",
        "exit",
        "quit",
        "changelog",
        "context",
        "tools",
        "hotkeys",
        "usage",
        "stats",
        "session",
        "dirs",
    ] {
        assert!(src.terminal_bound.iter().any(|b| b == name));
        assert!(
            src.forms
                .get(name)
                .unwrap()
                .iter()
                .all(|f| f.interaction == CommandInteraction::Terminal)
        );
    }
    for name in ["compact", "btw", "handoff", "todo", "export", "switch"] {
        assert!(!src.terminal_bound.iter().any(|b| b == name));
    }
}

// 16. gives model, switch, handoff and btw their own forms
#[test]
fn gives_model_switch_handoff_and_btw_their_own_forms() {
    let src = omp::source();
    assert_eq!(
        src.forms.get("model"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-model".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ])
    );
    assert_eq!(src.forms.get("switch"), src.forms.get("model"));
    assert_eq!(
        src.forms.get("handoff"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-handoff".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-handoff".to_string()),
            },
        ])
    );
    assert_eq!(
        src.forms.get("btw"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Terminal,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ])
    );
    assert_eq!(
        src.forms.get("modelpreset"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Terminal,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ])
    );
    assert_eq!(
        src.forms.get("move"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Terminal,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::Terminal,
                dialog: None,
            },
        ])
    );
    assert!(src.forms.get("todo").unwrap().contains(&CommandForm {
        match_kind: CommandFormMatch::Sub {
            sub: "edit".to_string()
        },
        interaction: CommandInteraction::Terminal,
        dialog: None,
    }));
    assert!(src.forms.get("advisor").unwrap().contains(&CommandForm {
        match_kind: CommandFormMatch::Sub {
            sub: "configure".to_string()
        },
        interaction: CommandInteraction::Terminal,
        dialog: None,
    }));
    assert_eq!(src.pin, Some(PinVersion::Single("18.12.3")));
}

// 17. drops review, autoresearch and green unless an extension installs them
#[test]
fn drops_review_autoresearch_and_green_unless_an_extension_installs_them() {
    let f = Fixture::new();
    let bare: Vec<String> = f.commands(&[]).into_iter().map(|r| r.name).collect();
    for name in ["review", "autoresearch", "green"] {
        assert!(!bare.contains(&name.to_string()));
    }
    let extension = f.home.join("bundled");
    put(
        &f.agent.join("config.yml"),
        &format!("extensions:\n  - {}\n", extension.display()),
    );
    put(&extension.join("commands/review.md"), "Review changes");
    let rows = f.commands(&[]);
    assert_eq!(
        rows.iter().find(|r| r.name == "review").unwrap().source,
        CommandSource::User
    );
    assert!(!rows.iter().any(|r| r.name == "green"));
}

// 18. matches the registry names exactly
#[test]
fn matches_the_registry_names_exactly() {
    let src = omp::source();
    for name in [
        "skillful",
        "ratchet",
        "modelpreset",
        "forget-approvals",
        "model",
        "switch",
        "init",
    ] {
        assert!(src.builtins.iter().any(|b| b == name));
    }
}

const PINNED_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "security",
        "Plan, run, inspect, import, and compare OMP-native security scans",
    ),
    ("settings", "Open settings menu"),
    ("setup", "Open provider setup"),
    ("plan", "Toggle plan mode (agent plans before executing)"),
    (
        "plan-review",
        "Re-open the plan review for the latest plan (plan mode only)",
    ),
    (
        "vibe",
        "Toggle vibe mode (direct persistent fast/good worker sessions; read-only toolset)",
    ),
    (
        "goal",
        "Toggle goal mode (persistent autonomous objective for this session)",
    ),
    (
        "guided-goal",
        "Have the agent interview you in chat, then set up goal mode",
    ),
    (
        "loop",
        "Toggle loop mode. While enabled, the next prompt you send re-submits after every yield. Bound it with a count/duration, or gate it with `--until '<cmd>'` / `--while '<cmd>'` — the command's exit status decides whether the next iteration runs.",
    ),
    ("queue", "Queue a message for after the agent yields"),
    ("model", "Switch model for this session"),
    (
        "switch",
        "Switch model for this session (same as alt+p); accepts fuzzy ids, provider/id, @role, :level",
    ),
    (
        "fast",
        "Toggle fast service (OpenAI service_tier=priority or ultrafast, Anthropic speed=fast, Google priority)",
    ),
    (
        "slow",
        "Toggle slow mode: flex tier on OpenAI/Google; on Anthropic, continue at low priority after the Claude session limit",
    ),
    (
        "skillful",
        "Toggle listing available skills in the system prompt (session only)",
    ),
    ("extended-context", "Toggle extended context windows"),
    (
        "computer",
        "Toggle the native computer-use eval prelude for this session",
    ),
    (
        "ratchet",
        "Build (or reuse) an eval for an LLM flow, then hillclimb it unattended",
    ),
    (
        "prewalk",
        "Arm, restart, or cancel a one-shot model handoff",
    ),
    (
        "modelpreset",
        "Save and switch model presets (role models + thinking level)",
    ),
    (
        "effort",
        "Set reasoning effort (thinking level, intelligence) for this session",
    ),
    (
        "advisor",
        "Toggle the advisor (a second model that reviews each turn and injects notes)",
    ),
    ("export", "Export session to HTML file"),
    ("trace", "Open this session's trace in the stats dashboard"),
    (
        "dump",
        "Copy session transcript to clipboard (and write LLM request JSON to tmp)",
    ),
    (
        "share",
        "Share session via an encrypted link (share server or secret gist)",
    ),
    ("collab", "Share this session live via a relay"),
    ("join", "Join a shared collab session"),
    ("leave", "Leave the collab session"),
    (
        "browser",
        "Toggle browser eval-prelude headless vs visible mode",
    ),
    ("copy", "Pick text or code from the conversation to copy"),
    (
        "open",
        "Open the last link from the conversation in your browser (or pick one with /copy)",
    ),
    ("todo", "View or modify the agent's todo list"),
    ("session", "Session management commands"),
    ("jobs", "Show async background jobs status"),
    ("usage", "Show provider usage and limits"),
    ("stats", "Launch the local stats dashboard"),
    ("changelog", "Show changelog entries"),
    ("hotkeys", "Show all keyboard shortcuts"),
    ("tools", "Show tools currently visible to the agent"),
    ("context", "Show estimated context usage breakdown"),
    ("extensions", "Open Extension Control Center dashboard"),
    (
        "agents",
        "Open the agents hub (per-agent model, prewalk, and advisor)",
    ),
    (
        "git",
        "Open the git UI (split diff viewer, staging, commit composer)",
    ),
    ("hub", "Open the live Agent Hub"),
    (
        "branch",
        "Rewind to a previous message, keeping the old path as a branch",
    ),
    (
        "fork",
        "Fork this session, or open it in a multiplexer pane or window",
    ),
    ("tree", "Navigate session tree (switch branches)"),
    ("login", "Login with OAuth provider"),
    ("logout", "Logout from OAuth provider"),
    ("mcp", "Manage MCP servers (add, list, remove, test)"),
    ("ssh", "Manage SSH hosts (add, list, remove)"),
    ("new", "Start a new session"),
    (
        "fresh",
        "Reset provider stream state without changing the local transcript",
    ),
    (
        "clear",
        "Clear the conversation context in place, keeping the session",
    ),
    ("delete", "Delete the current session and start a new one"),
    ("compact", "Manually compact the session context"),
    (
        "shake",
        "Drop heavy content from context (tool results, large blocks)",
    ),
    (
        "handoff",
        "Summarize the session into a handoff document and compact in place",
    ),
    ("resume", "Resume a different session"),
    (
        "pin",
        "Pin or unpin a session at the top of the resume list",
    ),
    (
        "btw",
        "Ask a side question, or browse this session's BTW history",
    ),
    ("tan", "Run a full background agent on tangential work"),
    (
        "omfg",
        "Forge a TTSR rule from a complaint to stop a recurring behavior",
    ),
    (
        "cleanse",
        "Detect and fix project diagnostics with weighted parallel subagents",
    ),
    ("retry", "Retry the last failed agent turn"),
    ("debug", "Open debug tools selector"),
    ("memory", "Inspect and operate memory maintenance"),
    (
        "rename",
        "Rename the current session (omit title to generate)",
    ),
    ("move", "Move the current session to a different directory"),
    (
        "wt",
        "Move this session into a new worktree, changes included",
    ),
    (
        "add-dir",
        "Add a workspace directory to this session (multi-root)",
    ),
    (
        "remove-dir",
        "Remove a workspace directory from this session",
    ),
    ("dirs", "List this session's workspace directories"),
    ("exit", "Exit the application"),
    (
        "restart",
        "Restart omp with the same launch flags, resuming this session",
    ),
    (
        "marketplace",
        "Manage marketplace plugin sources and installed plugins",
    ),
    ("plugins", "View and manage installed plugins"),
    (
        "reload-plugins",
        "Reload all plugins (skills, commands, hooks, tools, agents, MCP)",
    ),
    (
        "skills",
        "Search, install, and update skills from the skills.omp.sh registry",
    ),
    ("force", "Force next turn to use a specific tool"),
    ("live", "Start Codex-backed realtime voice mode"),
    (
        "record",
        "Start or stop recording this screen to a replayable file (omp play)",
    ),
    (
        "pause",
        "Freeze all agents (main, subagents, advisor) until resumed",
    ),
    (
        "forget-approvals",
        "Forget every file and folder approval Ask and remember has recorded",
    ),
    ("quit", "Quit the application"),
    ("seance", "Consult a saved session without resuming it"),
];

const PINNED_TUI_ONLY: &[&str] = &[
    "settings",
    "setup",
    "plan",
    "plan-review",
    "vibe",
    "goal",
    "guided-goal",
    "loop",
    "queue",
    "collab",
    "join",
    "leave",
    "copy",
    "open",
    "hotkeys",
    "extensions",
    "agents",
    "git",
    "hub",
    "branch",
    "fork",
    "tree",
    "login",
    "logout",
    "new",
    "clear",
    "delete",
    "resume",
    "btw",
    "tan",
    "omfg",
    "cleanse",
    "debug",
    "exit",
    "restart",
    "skills",
    "live",
    "record",
    "pause",
    "quit",
    "seance",
];

// 19. lists exactly the registry's names plus the embedded init
#[test]
fn lists_exactly_the_registrys_names_plus_the_embedded_init() {
    let src = omp::source();
    assert_eq!(PINNED_DESCRIPTIONS.len(), 87);
    let mut actual = src.builtins.clone();
    actual.sort();
    let mut expected: Vec<String> = PINNED_DESCRIPTIONS
        .iter()
        .map(|(k, _)| (*k).to_string())
        .chain(std::iter::once("init".to_string()))
        .collect();
    expected.sort();
    assert_eq!(actual, expected);
    assert_eq!(src.builtins.len(), 88);
}

// 20. lists seance as a terminal row, like every handleTui-only command except btw
#[test]
fn lists_seance_as_a_terminal_row_like_every_handle_tui_only_command_except_btw() {
    let f = Fixture::new();
    let src = omp::source();
    let rows = f.commands(&[]);
    assert_eq!(
        rows.iter().find(|r| r.name == "seance").unwrap().visibility,
        Some(CommandVisibility::Terminal)
    );
    for &name in PINNED_TUI_ONLY.iter().filter(|&&item| item != "btw") {
        assert!(src.terminal_bound.iter().any(|b| b == name));
    }
    assert!(!src.terminal_bound.iter().any(|b| b == "btw"));
}

// 21. describes every builtin row as the pinned registry does
#[test]
fn describes_every_builtin_row_as_the_pinned_registry_does() {
    let f = Fixture::new();
    let rows: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Builtin)
        .collect();
    let drift: Vec<&str> = PINNED_DESCRIPTIONS
        .iter()
        .filter(|&&(name, text)| {
            rows.iter()
                .find(|r| r.name == name)
                .map(|r| r.description.as_str())
                != Some(text)
        })
        .map(|&(name, _)| name)
        .collect();
    assert!(drift.is_empty(), "drift: {drift:?}");
}

// 22. drops a disabled provider's skills and commands, and lists them without the setting
#[test]
fn drops_a_disabled_providers_skills_and_commands_and_lists_them_without_the_setting() {
    let f = Fixture::new();
    f.skill_default(&f.home.join(".claude/skills"), "claude-user");
    f.skill_default(&f.cwd.join(".claude/skills"), "claude-project");
    f.skill_default(&f.agent.join("skills"), "native");
    put(
        &f.home.join(".claude/commands/claude-cmd.md"),
        "Claude command",
    );
    let listed: Vec<String> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name)
        .collect();
    assert!(listed.contains(&"skill:claude-user".to_string()));
    assert!(f.commands(&[]).iter().any(|r| r.name == "claude-cmd"));
    put(&f.agent.join("config.yml"), "disabledProviders: [claude]\n");
    let rows = f.commands(&[]);
    let skill_names: Vec<&str> = rows
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(skill_names, vec!["skill:native"]);
    assert!(!rows.iter().any(|r| r.name == "claude-cmd"));
}

// 23. lets enabledProviders opt a foreign user source in over its toggle, but never over disabledProviders
#[test]
fn lets_enabled_providers_opt_a_foreign_user_source_in_over_its_toggle_but_never_over_disabled_providers()
 {
    let f = Fixture::new();
    f.skill_default(&f.home.join(".claude/skills"), "claude-user");
    f.skill_default(&f.home.join(".codex/skills"), "codex-user");
    put(
        &f.agent.join("config.yml"),
        "skills:\n  enableClaudeUser: false\n  enableCodexUser: false\n  enableClaudeProject: false\n  enablePiUser: false\n  enablePiProject: false\nenabledProviders: [claude]\n",
    );
    let names: Vec<String> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name)
        .collect();
    assert_eq!(names, vec!["skill:claude-user"]);
    put(
        &f.agent.join("config.yml"),
        "skills:\n  enableClaudeUser: false\nenabledProviders: [claude]\ndisabledProviders: [claude]\n",
    );
    assert!(
        !f.commands(&[])
            .iter()
            .any(|r| r.name == "skill:claude-user")
    );
}

// 24. keeps a same-name skill with different content as namespace/name and drops identical copies
#[test]
fn keeps_a_same_name_skill_with_different_content_as_namespace_name_and_drops_identical_copies() {
    let f = Fixture::new();
    f.skill(&f.cwd.join(".omp/skills"), "deploy", "", "Project deploy.");
    f.skill(
        &f.home.join(".claude/skills"),
        "deploy",
        "",
        "Claude deploy.",
    );
    f.skill(&f.agent.join("skills"), "deploy", "", "Project deploy.");
    let plugin = f.home.join("my-plugin");
    f.skill(&plugin.join("skills"), "deploy", "", "Plugin deploy.");
    put(
        &f.agent.join("config.yml"),
        &format!("extensions:\n  - {}\n", plugin.display()),
    );
    let rows: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .collect();
    let mut names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "skill:claude/deploy",
            "skill:deploy",
            "skill:my-plugin/deploy"
        ]
    );
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "skill:deploy")
            .unwrap()
            .description,
        "Project deploy."
    );
}

// 25. drops a managed skill that an authored skill of the same name shadows, instead of namespacing it
#[test]
fn drops_a_managed_skill_that_an_authored_skill_of_the_same_name_shadows() {
    let f = Fixture::new();
    f.skill(&f.agent.join("skills"), "deploy", "", "Authored deploy.");
    f.skill(
        &f.agent.join("managed-skills"),
        "deploy",
        "",
        "Managed deploy.",
    );
    f.skill(
        &f.agent.join("managed-skills"),
        "learned",
        "",
        "Managed only.",
    );
    let rows: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source == CommandSource::Skill)
        .collect();
    let mut names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["skill:deploy", "skill:learned"]);
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "skill:deploy")
            .unwrap()
            .description,
        "Authored deploy."
    );
}

// 26. describes /resume as omp's session resume, a terminal session selector, not a goal flow
#[test]
fn describes_resume_as_omps_session_resume_a_terminal_session_selector() {
    let f = Fixture::new();
    let src = omp::source();
    let rows = f.commands(&[]);
    let row = rows.iter().find(|r| r.name == "resume").unwrap();
    assert_eq!(row.description, "Resume a different session");
    assert_eq!(row.visibility, Some(CommandVisibility::Terminal));
    assert!(
        src.forms
            .get("resume")
            .unwrap()
            .iter()
            .all(|form| form.interaction == CommandInteraction::Terminal)
    );
}

// 27. gives skill, command and prompt rows the canonical path as id
#[test]
fn gives_skill_command_and_prompt_rows_the_canonical_path_as_id() {
    let f = Fixture::new();
    f.skill_default(&f.agent.join("skills"), "native");
    put(&f.agent.join("commands/deploy.md"), "Deploy");
    put(&f.agent.join("prompts/ask.md"), "Ask");
    let rows: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .collect();
    assert_eq!(rows.len(), 3);
    for row in rows {
        let rel = if row.name == "skill:native" {
            "skills/native/SKILL.md"
        } else if row.name == "deploy" {
            "commands/deploy.md"
        } else {
            "prompts/ask.md"
        };
        let expected = fs::canonicalize(f.agent.join(rel))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(row.id.as_deref(), Some(expected.as_str()));
    }
}

// 28. reads extension arrays from the effective config.yml, project over user
#[test]
fn reads_extension_arrays_from_the_effective_config_yml_project_over_user() {
    let f = Fixture::new();
    let user = f.home.join("user-ext");
    let project = f.home.join("project-ext");
    f.skill_default(&user.join("skills"), "from-user");
    f.skill_default(&project.join("skills"), "from-project");
    put(
        &f.agent.join("config.yml"),
        &format!("extensions:\n  - {}\n", user.display()),
    );
    let plugin_names = || -> Vec<String> {
        f.commands(&[])
            .into_iter()
            .filter(|r| r.origin == Some(CommandOrigin::Plugin))
            .map(|r| r.name)
            .collect()
    };
    assert_eq!(plugin_names(), vec!["skill:from-user"]);
    put(
        &f.cwd.join(".omp/config.yml"),
        &format!("extensions:\n  - {}\n", project.display()),
    );
    assert_eq!(plugin_names(), vec!["skill:from-project"]);
    put(&f.agent.join("config.yml"), "");
    put(&f.cwd.join(".omp/config.yml"), "");
    put(
        &f.agent.join("settings.json"),
        &serde_json::json!({ "extensions": [user.to_string_lossy()] }).to_string(),
    );
    assert!(plugin_names().is_empty());
}

// 29. lists a skill reached through a symlinked alias root once, identified by its real file
#[test]
fn lists_a_skill_reached_through_a_symlinked_alias_root_once_identified_by_its_real_file() {
    let f = Fixture::new();
    f.skill_default(&f.home.join(".claude/skills"), "aliased");
    fs::create_dir_all(f.home.join(".agents")).unwrap();
    symlink(f.home.join(".claude/skills"), f.home.join(".agents/skills")).unwrap();
    let rows: Vec<_> = f
        .commands(&[])
        .into_iter()
        .filter(|r| r.name.ends_with("aliased"))
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "skill:aliased");
    assert_eq!(
        rows[0].id.as_deref(),
        Some(
            fs::canonicalize(f.home.join(".claude/skills/aliased/SKILL.md"))
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
}
