//! 1:1 port of `work/ovis/server/skills/agy.test.ts`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use ovis_skills_scanner::agy;
use ovis_skills_scanner::types::{
    CommandForm, CommandFormMatch, CommandInteraction, CommandOrigin, CommandProvenance,
    CommandSource, CommandTransport, CommandVisibility, ProcessRoots, pane_commands,
};

fn put(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn skill(path: &Path, fields: &str) {
    put(
        &path.join("SKILL.md"),
        &format!("---\ndescription: Probe skill. More detail.\n{fields}---\nProbe body\n"),
    );
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

// 1. discovers each agy root with nearest-project precedence and no undocumented global root
#[test]
fn discovers_each_agy_root_with_nearest_project_precedence_and_no_undocumented_global_root() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("repo");
    let cwd = repo.join("sub");
    put(&repo.join(".git"), "gitdir: fixture");
    for prefix in [".agents", ".agent", "_agents", "_agent"] {
        skill(&repo.join(prefix).join("skills").join(&prefix[1..]), "");
    }
    skill(&repo.join(".agents/skills/collision"), "");
    skill(&cwd.join(".agents/skills/collision"), "");
    skill(&home.join(".gemini/config/skills/personal"), "");
    skill(&home.join(".gemini/config/skills/collision"), "");
    skill(
        &home.join(".gemini/config/plugins/sample/skills/plugin-skill"),
        "",
    );
    skill(
        &home.join(".gemini/antigravity-cli/builtin/skills/bundled-skill"),
        "",
    );
    skill(
        &home.join(".gemini/antigravity-cli/skills/wrong-global"),
        "",
    );
    skill(&home.join(".agents/skills/outside-repo"), "");

    let cwd_s = s(&cwd);
    let home_s = s(home);
    let commands: Vec<_> = pane_commands(
        Some("agy"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    )
    .into_iter()
    .filter(|r| r.source == CommandSource::Skill)
    .collect();
    let actual: Vec<(&str, Option<CommandOrigin>)> = commands
        .iter()
        .map(|r| (r.name.as_str(), r.origin))
        .collect();
    assert_eq!(
        actual,
        vec![
            ("agent", Some(CommandOrigin::Project)),
            ("agents", Some(CommandOrigin::Project)),
            ("collision", Some(CommandOrigin::Project)),
            ("personal", Some(CommandOrigin::User)),
            ("plugin-skill", Some(CommandOrigin::Plugin)),
        ]
    );
    let personal = commands.iter().find(|r| r.name == "personal").unwrap();
    assert_eq!(
        personal.id.as_deref(),
        Some(
            home.join(".gemini/config/skills/personal/SKILL.md")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        personal.provenance,
        Some(CommandProvenance {
            transport: CommandTransport::Scan,
            verified: false,
        })
    );
}

// 2. requires descriptions, skips disabled skills, and scans only one level by default
#[test]
fn requires_descriptions_skips_disabled_skills_and_scans_only_one_level_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let root = home.join(".gemini/config/skills");
    skill(&root.join("enabled"), "name: renamed\n");
    skill(&root.join("disabled"), "disable-slash-command: true\n");
    skill(&root.join("group/nested"), "");
    put(
        &root.join("missing/SKILL.md"),
        "---\nname: missing\n---\nBody\n",
    );
    put(
        &root.join("blank/SKILL.md"),
        "---\ndescription: \" \"\n---\n",
    );
    let home_s = s(home);
    let names: Vec<String> = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    )
    .into_iter()
    .filter(|r| r.source == CommandSource::Skill)
    .map(|r| r.name)
    .collect();
    assert_eq!(names, vec!["renamed"]);
}

// 3. loads nested include_only registrations with path resolution and excludes
#[test]
fn loads_nested_include_only_registrations_with_path_resolution_and_excludes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("repo");
    let cwd = repo.join("sub");
    put(&repo.join(".git"), "gitdir: fixture");
    fs::create_dir_all(&cwd).unwrap();
    skill(&repo.join("shared/category/nested"), "");
    skill(&repo.join("shared/category/excluded"), "");
    skill(&home.join("extra/home-skill"), "");
    skill(&home.join("absolute/absolute-skill"), "");
    put(
        &repo.join(".agents/skills.json"),
        &serde_json::json!({
            "entries": [
                { "path": "shared", "include_only": ["category/nested", "category/excluded"], "exclude": ["category/excluded"] },
                { "path": "~/extra" },
                { "path": home.join("absolute").to_string_lossy() }
            ]
        })
        .to_string(),
    );
    let cwd_s = s(&cwd);
    let home_s = s(home);
    let commands: Vec<_> = pane_commands(
        Some("agy"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    )
    .into_iter()
    .filter(|r| r.source == CommandSource::Skill)
    .collect();
    let actual: Vec<(&str, Option<CommandOrigin>)> = commands
        .iter()
        .map(|r| (r.name.as_str(), r.origin))
        .collect();
    assert_eq!(
        actual,
        vec![
            ("absolute-skill", Some(CommandOrigin::Project)),
            ("home-skill", Some(CommandOrigin::Project)),
            ("nested", Some(CommandOrigin::Project)),
        ]
    );
}

// 4. offers only bundled skills loaded by the CLI
#[test]
fn offers_only_bundled_skills_loaded_by_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let bundled = home.join(".gemini/antigravity-cli/builtin/skills");
    for name in ["agy-customizations", "plugin", "kept"] {
        skill(&bundled.join(name), "");
    }
    let home_s = s(home);
    let commands = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let custom_sources: Vec<CommandSource> = commands
        .iter()
        .filter(|r| r.name == "agy-customizations")
        .map(|r| r.source)
        .collect();
    assert_eq!(custom_sources, vec![CommandSource::Builtin]);
    let skill_names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert!(skill_names.is_empty());
}

// 5. retains the recorded palette and aliases
#[test]
fn retains_the_recorded_palette_and_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let home_s = s(dir.path());
    let commands = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let mut names: Vec<&str> = commands.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    let mut expected = vec![
        "add-dir",
        "agents",
        "agy-customizations",
        "antigravity-guide",
        "artifact",
        "boost",
        "branch",
        "browser",
        "btw",
        "changelog",
        "clear",
        "codesearch",
        "compact",
        "config",
        "context",
        "conversation",
        "copy",
        "credits",
        "cs",
        "diff",
        "effort",
        "exit",
        "fast",
        "feedback",
        "fork",
        "goal",
        "grill-me",
        "help",
        "hooks",
        "keybindings",
        "learn",
        "logout",
        "mcp",
        "model",
        "new",
        "open",
        "permissions",
        "plan",
        "planning",
        "plugin",
        "quit",
        "quota",
        "record",
        "remote-control",
        "rename",
        "resume",
        "rewind",
        "schedule",
        "search",
        "skills",
        "statusline",
        "switch",
        "tasks",
        "teamwork",
        "teamwork-preview",
        "title",
        "undo",
        "usage",
        "voice",
    ];
    expected.sort();
    assert_eq!(names, expected);
    assert!(
        commands
            .iter()
            .filter(|r| ["usage", "credits", "changelog"].contains(&r.name.as_str()))
            .all(|r| r.source == CommandSource::Builtin)
    );
    assert!(commands.iter().all(|r| r.source == CommandSource::Builtin));
}

// 6. lists only the bundled skills loaded by Antigravity CLI
#[test]
fn lists_only_the_bundled_skills_loaded_by_antigravity_cli() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let bundled = home.join(".gemini/antigravity-cli/builtin/skills");
    for name in [
        "agy-customizations",
        "antigravity-guide",
        "automation",
        "browser",
        "browser-agent",
        "code-review",
        "creative-writing",
        "data-analysis",
        "design",
    ] {
        skill(&bundled.join(name), "");
    }
    for name in ["agy-customizations", "antigravity-guide"] {
        skill(&home.join(".gemini/config/skills").join(name), "");
    }
    let home_s = s(home);
    let commands = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let builtin_names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Builtin)
        .map(|r| r.name.as_str())
        .collect();
    assert!(builtin_names.contains(&"agy-customizations"));
    assert!(builtin_names.contains(&"antigravity-guide"));
    let bundled_skills: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill && r.origin == Some(CommandOrigin::Bundled))
        .map(|r| r.name.as_str())
        .collect();
    assert!(bundled_skills.is_empty());
}

// 7. offers every former exclusion as a terminal command
#[test]
fn offers_every_former_exclusion_as_a_terminal_command() {
    let src = agy::source();
    let former = [
        "model",
        "resume",
        "config",
        "permissions",
        "agents",
        "hooks",
        "mcp",
        "plugin",
        "skills",
        "voice",
        "effort",
        "keybindings",
        "usage",
        "credits",
        "changelog",
    ];
    for name in former {
        assert!(
            src.builtins.iter().any(|b| b == name),
            "missing builtin {name}"
        );
        assert!(
            src.terminal_bound.iter().any(|b| b == name),
            "missing terminal_bound {name}"
        );
    }
    assert_eq!(
        src.forms.get("usage"),
        Some(&vec![CommandForm::bare(CommandInteraction::Terminal)])
    );
}

// 8. keeps the panels, pickers and forms that hold the screen in the terminal
#[test]
fn keeps_the_panels_pickers_and_forms_that_hold_the_screen_in_the_terminal() {
    let src = agy::source();
    let held = [
        "artifact",
        "codesearch",
        "cs",
        "search",
        "context",
        "diff",
        "help",
        "tasks",
        "rewind",
        "undo",
        "feedback",
        "logout",
    ];
    for name in held {
        assert!(src.terminal_bound.iter().any(|b| b == name));
        assert_eq!(
            src.forms.get(name),
            Some(&vec![CommandForm::bare(CommandInteraction::Terminal)])
        );
    }
    assert_eq!(
        src.forms.get("open"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Unknown,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::Terminal,
                dialog: None,
            },
        ])
    );
    for name in ["compact", "clear", "new", "fork", "title"] {
        assert!(!src.terminal_bound.iter().any(|b| b == name));
    }
}

// 9. isolated scan lists config as a terminal command
#[test]
fn isolated_scan_lists_config_as_a_terminal_command() {
    let dir = tempfile::tempdir().unwrap();
    let home_s = s(dir.path());
    let commands = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    for name in [
        "model",
        "resume",
        "config",
        "permissions",
        "agents",
        "hooks",
        "mcp",
        "plugin",
        "skills",
        "voice",
        "effort",
        "keybindings",
    ] {
        let row = commands.iter().find(|r| r.name == name).unwrap();
        assert_eq!(row.visibility, Some(CommandVisibility::Terminal));
        assert_eq!(
            row.forms,
            Some(vec![CommandForm::bare(CommandInteraction::Terminal)])
        );
    }
    let cfg = commands.iter().find(|r| r.name == "config").unwrap();
    assert_eq!(cfg.visibility, Some(CommandVisibility::Terminal));
    let usage = commands.iter().find(|r| r.name == "usage").unwrap();
    assert_eq!(usage.visibility, Some(CommandVisibility::Terminal));
    assert_eq!(
        usage.forms,
        Some(vec![CommandForm::bare(CommandInteraction::Terminal)])
    );
}

// 10. includes the current CLI commands and aliases
#[test]
fn includes_the_current_cli_commands_and_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let home_s = s(dir.path());
    let commands = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let names: Vec<&str> = commands.iter().map(|r| r.name.as_str()).collect();
    for expected in [
        "credits",
        "fast",
        "planning",
        "compact",
        "switch",
        "conversation",
        "teamwork",
        "record",
    ] {
        assert!(names.contains(&expected), "missing {expected}");
    }
}

// 11. gives aliases the canonical command visibility and forms
#[test]
fn gives_aliases_the_canonical_command_visibility_and_forms() {
    let dir = tempfile::tempdir().unwrap();
    let home_s = s(dir.path());
    let commands = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    for (alias, canonical) in [
        ("switch", "resume"),
        ("conversation", "resume"),
        ("record", "voice"),
        ("quota", "usage"),
    ] {
        let alias_row = commands.iter().find(|r| r.name == alias).unwrap();
        let canonical_row = commands.iter().find(|r| r.name == canonical).unwrap();
        assert_eq!(alias_row.visibility, canonical_row.visibility);
        assert_eq!(alias_row.forms, canonical_row.forms);
    }
}

// 12. describes record as microphone dictation into the prompt
#[test]
fn describes_record_as_microphone_dictation_into_the_prompt() {
    let src = agy::source();
    assert_eq!(
        src.descriptions.get("record").map(String::as_str),
        Some("Dictate a prompt using your microphone")
    );
}

// 13. lists a skill reached through a symlinked alias root once, identified by its real file
#[test]
fn lists_a_skill_reached_through_a_symlinked_alias_root_once_identified_by_its_real_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let config = home.join(".gemini/config");
    skill(&config.join("skills/aliased"), "");
    fs::create_dir_all(config.join("plugins/mirror")).unwrap();
    symlink(config.join("skills"), config.join("plugins/mirror/skills")).unwrap();
    let home_s = s(home);
    let rows: Vec<_> = pane_commands(
        Some("agy"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    )
    .into_iter()
    .filter(|r| r.name == "aliased")
    .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].origin, Some(CommandOrigin::User));
    assert_eq!(
        rows[0].id.as_deref(),
        Some(
            fs::canonicalize(config.join("skills/aliased/SKILL.md"))
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
}
