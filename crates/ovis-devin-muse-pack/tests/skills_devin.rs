//! Port of `ovis/server/skills/devin.test.ts` (100% self-contained).

use std::fs;
use std::path::{Path, PathBuf};

use ovis_devin_muse_pack::{devin_command_source, devin_pane_commands};
use ovis_skills_scanner::types::{
    AgentCommandContext, CommandForm, CommandInteraction, CommandOrigin, CommandSource,
    CommandTransport, CommandVisibility, PinVersion, ProcessRoots, SlashCommand,
};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let cwd = root.join("project");
        fs::create_dir_all(cwd.join(".git")).expect("create .git");
        Self {
            _dir: dir,
            root,
            home,
            cwd,
        }
    }

    fn put(&self, path: impl AsRef<Path>, content: &str) {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(p, content).expect("write file");
    }

    fn put_default(&self, path: impl AsRef<Path>) {
        self.put(
            path,
            "---\ndescription: Test skill. More information.\n---\nBody",
        );
    }

    fn commands(&self, environ: &[String]) -> Vec<SlashCommand> {
        devin_pane_commands(
            Some(&self.cwd.to_string_lossy()),
            &self.home.to_string_lossy(),
            ProcessRoots {
                environ: Some(environ.to_vec()),
                ..Default::default()
            },
            None,
            None,
        )
    }

    fn skills(&self, environ: &[String]) -> Vec<SlashCommand> {
        self.commands(environ)
            .into_iter()
            .filter(|cmd| {
                cmd.source == CommandSource::Skill && cmd.origin != Some(CommandOrigin::Bundled)
            })
            .collect()
    }
}

#[test]
fn loads_native_user_and_project_roots_with_directory_names_and_origin() {
    let f = Fixture::new();
    for path in [
        ".config/devin/skills/user",
        ".config/cognition/skills/cognition",
        ".agents/skills/agents",
    ] {
        f.put(
            f.home.join(path).join("SKILL.md"),
            "---\nname: display-only\ndescription: Test description.\n---",
        );
    }
    for path in [
        ".devin/skills/project",
        ".cognition/skills/project-cognition",
        ".agents/skills/project-agents",
    ] {
        f.put(
            f.cwd.join(path).join("SKILL.md"),
            "---\nname: display-only\ndescription: Test description.\n---",
        );
    }
    f.put_default(f.cwd.join(".devin/skills/nested/child/SKILL.md"));
    let result: Vec<(String, Option<CommandOrigin>)> = f
        .skills(&[])
        .into_iter()
        .map(|c| (c.name, c.origin))
        .collect();
    assert_eq!(
        result,
        vec![
            ("agents".to_string(), Some(CommandOrigin::User)),
            ("cognition".to_string(), Some(CommandOrigin::User)),
            ("project".to_string(), Some(CommandOrigin::Project)),
            ("project-agents".to_string(), Some(CommandOrigin::Project)),
            (
                "project-cognition".to_string(),
                Some(CommandOrigin::Project)
            ),
            ("user".to_string(), Some(CommandOrigin::User)),
        ]
    );
}

#[test]
fn pins_recorded_source_collision_and_native_root_precedence() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    for root in [
        ".devin/skills",
        ".cognition/skills",
        ".agents/skills",
        ".claude/skills",
    ] {
        f.put_default(f.cwd.join(root).join("collision/SKILL.md"));
    }
    f.put_default(f.home.join(".agents/skills/herdr/SKILL.md"));
    f.put_default(f.cwd.join(".devin/skills/herdr/SKILL.md"));
    let result: Vec<(String, Option<CommandOrigin>)> = f
        .skills(&[])
        .into_iter()
        .map(|c| (c.name, c.origin))
        .collect();
    assert_eq!(
        result,
        vec![
            ("agents:herdr".to_string(), Some(CommandOrigin::User)),
            ("claude:collision".to_string(), Some(CommandOrigin::Project)),
            ("devin:collision".to_string(), Some(CommandOrigin::Project)),
            ("devin:herdr".to_string(), Some(CommandOrigin::Project)),
        ]
    );
}

#[test]
fn project_replaces_user_within_one_namespace_without_duplicate_rows() {
    let f = Fixture::new();
    f.put_default(f.home.join(".config/devin/skills/shared/SKILL.md"));
    f.put_default(f.cwd.join(".devin/skills/shared/SKILL.md"));
    let skills = f.skills(&[]);
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "shared");
    assert_eq!(skills[0].description, "Test skill. More information.");
    assert_eq!(skills[0].source, CommandSource::Skill);
    assert_eq!(skills[0].origin, Some(CommandOrigin::Project));
    assert!(
        skills[0]
            .id
            .as_deref()
            .unwrap_or("")
            .ends_with("/project/.devin/skills/shared/SKILL.md")
    );
}

#[test]
fn hides_model_only_and_empty_trigger_lists_without_hiding_default_or_user_triggers() {
    let f = Fixture::new();
    f.put_default(f.cwd.join(".devin/skills/default/SKILL.md"));
    for (name, triggers) in [
        ("hidden", "[model]"),
        ("empty", "[]"),
        ("visible", "[user]"),
    ] {
        f.put(
            f.cwd.join(".devin/skills").join(name).join("SKILL.md"),
            &format!("---\ntriggers: {triggers}\n---"),
        );
    }
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["default", "visible"]);
}

#[test]
fn imports_recursive_claude_windsurf_copilot_and_cursor_skills_when_enabled() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":true,"windsurf":true,"copilot":true,"cursor":true}}"#,
    );
    f.put_default(f.cwd.join(".claude/skills/group/claude/SKILL.md"));
    f.put_default(f.home.join(".claude/skills/personal/SKILL.md"));
    f.put_default(f.cwd.join(".claude/commands/docs/release.md"));
    f.put_default(f.cwd.join(".github/skills/group/copilot/SKILL.md"));
    f.put_default(f.home.join(".copilot/skills/group/global/SKILL.md"));
    f.put_default(f.cwd.join(".windsurf/skills/windsurf/SKILL.md"));
    f.put_default(
        f.home
            .join(".codeium/windsurf/skills/global-windsurf/SKILL.md"),
    );
    f.put_default(f.cwd.join(".cursor/skills/group/project-cursor/SKILL.md"));
    f.put_default(f.home.join(".cursor/skills/group/global-cursor/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert_eq!(
        names,
        vec![
            "claude",
            "copilot",
            "docs:release",
            "global",
            "global-cursor",
            "global-windsurf",
            "personal",
            "project-cursor",
            "windsurf",
        ]
    );
}

#[test]
fn jsonc_disabled_imports_hide_user_and_project_imports_while_native_roots_remain() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{
    // Imports are disabled; strings containing URLs and trailing-comma text stay intact.
    "example": "https://example.com/a,}",
    "read_config_from": {"claude": false, "windsurf": false, "copilot": false,},
  }"#,
    );
    f.put(
        f.cwd.join(".devin/config.json"),
        r#"{"read_config_from":{"claude":false,"windsurf":false,"copilot":false}}"#,
    );
    for base in [&f.home, &f.cwd] {
        f.put_default(base.join(".claude/skills/claude/SKILL.md"));
        f.put_default(base.join(".agents/skills/native/SKILL.md"));
    }
    f.put_default(f.cwd.join(".claude/commands/hidden.md"));
    f.put_default(f.cwd.join(".github/skills/copilot/SKILL.md"));
    f.put_default(f.cwd.join(".windsurf/skills/windsurf/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["native"]);
}

#[test]
fn defaults_user_and_project_claude_skill_roots_on_with_no_config() {
    let f = Fixture::new();
    f.put_default(f.home.join(".claude/skills/x/SKILL.md"));
    f.put_default(f.cwd.join(".claude/skills/project-only/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["project-only", "x"]);
}

#[test]
fn disables_claude_skill_only_when_read_config_from_says_false() {
    let f = Fixture::new();
    f.put_default(f.home.join(".claude/skills/x/SKILL.md"));
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":false}}"#,
    );
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert!(!names.contains(&"x".to_string()));
}

#[test]
fn treats_invalid_read_config_from_array_as_defaults() {
    let f = Fixture::new();
    f.put_default(f.home.join(".claude/skills/x/SKILL.md"));
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":["cursor"]}"#,
    );
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert!(names.contains(&"x".to_string()));
}

#[test]
fn leaves_non_colliding_imported_claude_skill_unqualified() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    f.put_default(f.home.join(".claude/skills/x/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert!(names.contains(&"x".to_string()));
    assert!(!names.contains(&"claude:x".to_string()));
}

#[test]
fn qualifies_imported_and_native_skills_when_names_collide() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    f.put_default(f.home.join(".claude/skills/x/SKILL.md"));
    f.put_default(f.cwd.join(".devin/skills/x/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["claude:x", "devin:x"]);
}

#[test]
fn project_opt_out_does_not_disable_user_claude_skill_root() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    f.put(
        f.cwd.join(".devin/config.json"),
        r#"{"read_config_from":{"claude":false}}"#,
    );
    f.put_default(f.home.join(".claude/skills/x/SKILL.md"));
    f.put_default(f.cwd.join(".claude/skills/project-only/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["x"]);
}

#[test]
fn user_opt_out_also_disables_project_claude_skill_root() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":false}}"#,
    );
    f.put(
        f.cwd.join(".devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    f.put_default(f.home.join(".claude/skills/user-only/SKILL.md"));
    f.put_default(f.cwd.join(".claude/skills/project-only/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert!(names.is_empty());
}

#[test]
fn disables_both_claude_skill_roots_when_both_configs_say_false() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":false}}"#,
    );
    f.put(
        f.cwd.join(".devin/config.json"),
        r#"{"read_config_from":{"claude":false}}"#,
    );
    f.put_default(f.home.join(".claude/skills/user-only/SKILL.md"));
    f.put_default(f.cwd.join(".claude/skills/project-only/SKILL.md"));
    let names: Vec<String> = f.skills(&[]).into_iter().map(|c| c.name).collect();
    assert!(names.is_empty());
}

#[test]
fn honors_process_xdg_and_user_opt_outs_for_project_imports() {
    let f = Fixture::new();
    let config = f.root.join("config");
    let copilot = f.root.join("copilot");
    f.put(
        config.join("devin/config.json"),
        r#"{"read_config_from":{"claude":false,"copilot":true}}"#,
    );
    f.put_default(config.join("devin/skills/xdg/SKILL.md"));
    f.put_default(f.home.join(".config/devin/skills/wrong/SKILL.md"));
    f.put_default(copilot.join("skills/custom/SKILL.md"));
    f.put(
        f.cwd.join(".devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    f.put_default(f.cwd.join(".claude/skills/enabled/SKILL.md"));
    let env = vec![
        format!("XDG_CONFIG_HOME={}", config.display()),
        format!("COPILOT_HOME={}", copilot.display()),
    ];
    let names: Vec<String> = f.skills(&env).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["custom", "xdg"]);
}

#[cfg(unix)]
#[test]
fn loads_plugin_manifests_relocated_skills_and_disabled_roots_without_following_cycles() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let data = f.root.join("data");
    let plugins = data.join("devin/cli/plugins");
    f.put(
        plugins.join("cache/active/.devin-plugin/plugin.json"),
        r#"{"name":"tools","skills":["custom"]}"#,
    );
    f.put_default(plugins.join("cache/active/custom/review/SKILL.md"));
    f.put_default(plugins.join("cache/active/skills/wrong/SKILL.md"));
    f.put(
        plugins.join("disabled/.claude-plugin/plugin.json"),
        r#"{"name":"off","skills":[]}"#,
    );
    f.put_default(plugins.join("disabled/skills/hidden/SKILL.md"));
    symlink(&plugins, plugins.join("cycle")).expect("symlink cycle");
    let env = vec![format!("XDG_DATA_HOME={}", data.display())];
    let skills = f.skills(&env);
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "tools:review");
    assert_eq!(skills[0].description, "Test skill. More information.");
    assert_eq!(skills[0].source, CommandSource::Skill);
    assert_eq!(skills[0].origin, Some(CommandOrigin::Plugin));
    assert!(
        skills[0]
            .id
            .as_deref()
            .unwrap_or("")
            .contains("/cache/active/custom/review/SKILL.md")
    );
}

#[test]
fn keeps_devin_commands_and_lists_formerly_omitted_terminal_screens() {
    let f = Fixture::new();
    let names: Vec<String> = f.commands(&[]).into_iter().map(|c| c.name).collect();
    for name in [
        "login",
        "goal",
        "code",
        "fusion",
        "share",
        "cloud",
        "handoff",
        "pickup",
        "ssh",
        "bypass-permissions",
        "models",
        "debug",
        "workspaces",
        "normal",
        "rename",
        "mcp",
        "upload-secrets",
        "declarative-repo-setup",
    ] {
        assert!(names.contains(&name.to_string()), "missing {name}");
    }
    for name in ["repo", "platform"] {
        assert!(!names.contains(&name.to_string()), "unexpected {name}");
    }
}

#[test]
fn describes_devin_terminal_bound_and_picker_forms_in_scanner_source() {
    let source = devin_command_source();
    let terminal = [
        "status",
        "context",
        "session-stats",
        "help",
        "usage",
        "workspaces",
        "recap",
        "steps",
    ];
    for name in terminal
        .iter()
        .chain(["model", "fusion", "org", "billing"].iter())
    {
        assert!(source.terminal_bound.iter().any(|t| t == name));
    }
    for name in terminal.iter().chain(
        [
            "model",
            "fusion",
            "org",
            "billing",
            "shortcuts",
            "btw",
            "handoff",
            "logout",
        ]
        .iter(),
    ) {
        assert_eq!(
            source.forms.get(*name),
            Some(&vec![CommandForm::bare(CommandInteraction::Terminal)])
        );
    }
    for name in ["mode", "revert", "bug"] {
        assert_eq!(
            source.forms.get(name).and_then(|v| v.first()),
            Some(&CommandForm::bare(CommandInteraction::Terminal))
        );
    }
    assert_eq!(
        source.forms.get("mode").and_then(|v| v.get(1)),
        Some(&CommandForm::other(CommandInteraction::None))
    );
    assert_eq!(
        source.forms.get("add-dir"),
        Some(&vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::other(CommandInteraction::Terminal),
        ])
    );
    assert_eq!(source.pin, Some(PinVersion::Single("3000.11.92")));
}

#[test]
fn every_devin_discovered_skill_has_stable_identity() {
    let f = Fixture::new();
    f.put_default(f.cwd.join(".devin/skills/local/SKILL.md"));
    f.put(
        f.home.join(".config/devin/config.json"),
        r#"{"read_config_from":{"claude":true}}"#,
    );
    f.put_default(f.home.join(".claude/skills/imported/SKILL.md"));
    let source = devin_command_source();
    let discovered = source.discover(&AgentCommandContext {
        home: f.home.to_string_lossy().into_owned(),
        cwd: Some(f.cwd.to_string_lossy().into_owned()),
        repo_root: Some(f.cwd.to_string_lossy().into_owned()),
        ..Default::default()
    });
    assert!(
        discovered
            .iter()
            .filter(|c| c.source == CommandSource::Skill)
            .all(|c| c.id.as_deref().is_some_and(|id| !id.is_empty()))
    );
}

#[test]
fn catalog_core_marks_devin_terminal_commands_and_bundled_skills() {
    let f = Fixture::new();
    let commands = f.commands(&[]);
    let status = commands
        .iter()
        .find(|c| c.name == "status")
        .expect("status");
    assert_eq!(status.visibility, Some(CommandVisibility::Terminal));
    assert_eq!(
        status.forms,
        Some(vec![CommandForm::bare(CommandInteraction::Terminal)])
    );
    assert_eq!(
        status.provenance.map(|p| (p.transport, p.verified)),
        Some((CommandTransport::Static, false))
    );

    let upload = commands
        .iter()
        .find(|c| c.name == "upload-secrets")
        .expect("upload-secrets");
    assert_eq!(upload.source, CommandSource::Builtin);
    assert_eq!(
        upload.provenance.map(|p| (p.transport, p.verified)),
        Some((CommandTransport::Static, false))
    );
}

#[test]
fn lists_mcp_prompts_declared_by_configured_servers_without_connecting() {
    let f = Fixture::new();
    f.put(
        f.home.join(".config/devin/mcp_config.json"),
        r#"{"mcpServers":{"linear":{"command":"unused","prompts":["bug_report","triage"]},"disabled":{"command":"unused","disabled":true,"prompts":["private"]}}}"#,
    );
    f.put(
        f.cwd.join(".devin/mcp_config.json"),
        r#"{"mcpServers":{"project":{"url":"https://example.invalid/mcp","prompts":["review"]}}}"#,
    );
    let source = devin_command_source();
    let discovered = source.discover(&AgentCommandContext {
        home: f.home.to_string_lossy().into_owned(),
        cwd: Some(f.cwd.to_string_lossy().into_owned()),
        repo_root: Some(f.cwd.to_string_lossy().into_owned()),
        ..Default::default()
    });
    let mcp: Vec<String> = discovered
        .into_iter()
        .filter(|c| c.name.starts_with("mcp__"))
        .map(|c| c.name)
        .collect();
    assert_eq!(
        mcp,
        vec![
            "mcp__linear__bug_report",
            "mcp__linear__triage",
            "mcp__project__review",
        ]
    );
}

#[cfg(unix)]
#[test]
fn lists_skill_reached_through_symlinked_alias_root_once_by_real_file() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let real = f.home.join(".config/devin/skills");
    f.put_default(real.join("aliased/SKILL.md"));
    fs::create_dir_all(f.home.join(".agents")).expect("mkdir");
    symlink(&real, f.home.join(".agents/skills")).expect("symlink");
    let rows: Vec<SlashCommand> = f
        .skills(&[])
        .into_iter()
        .filter(|c| c.name == "aliased")
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].origin, Some(CommandOrigin::User));
    assert_eq!(
        rows[0].id,
        Some(
            fs::canonicalize(real.join("aliased/SKILL.md"))
                .expect("canon")
                .to_string_lossy()
                .into_owned()
        )
    );
}

#[cfg(unix)]
#[test]
fn identifies_imported_claude_project_command_by_real_file_and_dedupes_linked_native() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let shared = f.root.join("shared");
    f.put(shared.join("ship.md"), "Ship it\n");
    fs::create_dir_all(f.cwd.join(".claude")).expect("mkdir");
    symlink(&shared, f.cwd.join(".claude/commands")).expect("symlink");
    let rows: Vec<SlashCommand> = f
        .commands(&[])
        .into_iter()
        .filter(|c| c.name == "ship")
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].id,
        Some(
            fs::canonicalize(shared.join("ship.md"))
                .expect("canon")
                .to_string_lossy()
                .into_owned()
        )
    );

    // Linked native skill listed once under native name; different file still collides.
    let f2 = Fixture::new();
    let native = f2.home.join(".config/devin/skills");
    f2.put_default(native.join("linked/SKILL.md"));
    fs::create_dir_all(f2.home.join(".claude")).expect("mkdir");
    symlink(&native, f2.home.join(".claude/skills")).expect("symlink");
    f2.put_default(native.join("other/SKILL.md"));
    f2.put_default(f2.cwd.join(".claude/skills/other/SKILL.md"));
    let skills = f2.skills(&[]);
    let names: Vec<String> = skills.iter().map(|c| c.name.clone()).collect();
    assert_eq!(
        names
            .iter()
            .filter(|n| n.ends_with("linked"))
            .cloned()
            .collect::<Vec<_>>(),
        vec!["linked"]
    );
    let linked = skills.iter().find(|c| c.name == "linked").expect("linked");
    assert_eq!(linked.origin, Some(CommandOrigin::User));
    assert_eq!(
        linked.id,
        Some(
            fs::canonicalize(native.join("linked/SKILL.md"))
                .expect("canon")
                .to_string_lossy()
                .into_owned()
        )
    );
    assert!(names.contains(&"devin:other".to_string()));
    assert!(names.contains(&"claude:other".to_string()));
}
