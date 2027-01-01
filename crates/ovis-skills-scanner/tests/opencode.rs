//! 1:1 port of `work/ovis/server/skills/opencode.test.ts`.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use ovis_skills_scanner::opencode::{self, MAX_COMMAND_FILES};
use ovis_skills_scanner::types::{
    AgentCommandContext, CommandForm, CommandFormMatch, CommandInteraction, CommandOrigin,
    CommandProvenance, CommandSource, CommandTransport, CommandTrigger, CommandVisibility,
    PinVersion, ProcessRoots, locale_cmp, pane_commands,
};

fn put(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn skill_json(path: &Path, name_json: &str, desc_json: &str, extra: &str) {
    put(
        &path.join("SKILL.md"),
        &format!("---\nname: {name_json}\ndescription: {desc_json}\n{extra}---\nBody\n"),
    );
}

fn skill(path: &Path, name: &str) {
    skill_json(
        path,
        &serde_json::to_string(name).unwrap(),
        "\"First sentence. Second sentence.\"",
        "",
    );
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    cwd: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    let repo = root.join("repo");
    let cwd = repo.join("packages").join("app");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let config = home.join(".config").join("opencode");
    Fixture {
        _dir: dir,
        root,
        home,
        repo,
        cwd,
        config,
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn ctx(f: &Fixture, version: Option<&str>, environ: Vec<String>) -> AgentCommandContext {
    AgentCommandContext {
        home: s(&f.home),
        cwd: Some(s(&f.cwd)),
        repo_root: Some(s(&f.repo)),
        env: Some(environ.clone()),
        roots: ProcessRoots {
            environ: Some(environ),
            ..Default::default()
        },
        version: version.map(String::from),
        server_env: None,
    }
}

fn by_name<T>(mut rows: Vec<T>, name_fn: impl Fn(&T) -> &str) -> Vec<T> {
    rows.sort_by(|a, b| locale_cmp(name_fn(a), name_fn(b)));
    rows
}

// 1. loads recursive native and external roots up to the repository boundary with origins
#[test]
fn loads_recursive_native_and_external_roots_up_to_the_repository_boundary_with_origins() {
    let f = fixture();
    skill(&f.config.join("skill/nested/native"), "native");
    skill_json(
        &f.config.join("skills/plural"),
        "\"plural\"",
        "\"Description\"",
        "metadata:\n  opencode/slash: false\n",
    );
    skill(&f.home.join(".claude/skills/claude"), "claude");
    skill(&f.home.join(".agents/skills/shared"), "shared");
    skill(&f.repo.join(".opencode/skills/project"), "project");
    skill(&f.cwd.join(".opencode/skill/local"), "local");
    skill(
        &f.repo.join(".claude/skills/external-project"),
        "external-project",
    );
    skill(&f.cwd.join(".agents/skills/local-agents"), "local-agents");
    skill(&f.root.join(".opencode/skills/outside"), "outside");
    symlink(f.config.join("skills"), f.config.join("skills/loop")).unwrap();

    let cwd_s = s(&f.cwd);
    let home_s = s(&f.home);
    let commands = pane_commands(
        Some("opencode"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let actual: Vec<(&str, Option<CommandOrigin>)> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| (r.name.as_str(), r.origin))
        .collect();
    assert_eq!(
        actual,
        vec![
            ("claude", Some(CommandOrigin::User)),
            ("customize-opencode", Some(CommandOrigin::Bundled)),
            ("external-project", Some(CommandOrigin::Project)),
            ("local", Some(CommandOrigin::Project)),
            ("local-agents", Some(CommandOrigin::Project)),
            ("native", Some(CommandOrigin::User)),
            ("plural", Some(CommandOrigin::User)),
            ("project", Some(CommandOrigin::Project)),
            ("shared", Some(CommandOrigin::User)),
        ]
    );
}

// 2. omits every external root when the pane sets OPENCODE_DISABLE_EXTERNAL_SKILLS
#[test]
fn omits_every_external_root_when_the_pane_sets_opencode_disable_external_skills() {
    let f = fixture();
    skill(&f.config.join("skills/native"), "native");
    for directory in [&f.home, &f.cwd] {
        for kind in [".claude", ".agents"] {
            let name = format!("{}-external", &kind[1..]);
            skill(&directory.join(kind).join("skills").join(&name), &name);
        }
    }
    let roots = ProcessRoots {
        environ: Some(vec!["OPENCODE_DISABLE_EXTERNAL_SKILLS=1".to_string()]),
        ..Default::default()
    };
    let cwd_s = s(&f.cwd);
    let home_s = s(&f.home);
    let commands = pane_commands(Some("opencode"), Some(&cwd_s), &home_s, roots, None, None);
    let names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, vec!["customize-opencode", "native"]);
}

// 3-4. omits only the Claude roots when the pane sets OPENCODE_DISABLE_CLAUDE_CODE_SKILLS / OPENCODE_DISABLE_CLAUDE_CODE
fn check_claude_disable_flag(flag: &str) {
    let f = fixture();
    skill(&f.config.join("skills/native"), "native");
    for directory in [&f.home, &f.cwd] {
        for kind in [".claude", ".agents"] {
            let name = format!("{}-external", &kind[1..]);
            skill(&directory.join(kind).join("skills").join(&name), &name);
        }
    }
    let roots = ProcessRoots {
        environ: Some(vec![format!("{flag}=1")]),
        ..Default::default()
    };
    let cwd_s = s(&f.cwd);
    let home_s = s(&f.home);
    let commands = pane_commands(Some("opencode"), Some(&cwd_s), &home_s, roots, None, None);
    let names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["agents-external", "customize-opencode", "native"]
    );
}

#[test]
fn omits_only_the_claude_roots_when_the_pane_sets_opencode_disable_claude_code_skills() {
    check_claude_disable_flag("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS");
}

#[test]
fn omits_only_the_claude_roots_when_the_pane_sets_opencode_disable_claude_code() {
    check_claude_disable_flag("OPENCODE_DISABLE_CLAUDE_CODE");
}

// 5. honors the pane config directory rather than the server environment
#[test]
fn honors_the_pane_config_directory_rather_than_the_server_environment() {
    let f = fixture();
    skill(&f.config.join("skills/default"), "default");
    let custom = f.root.join("custom");
    skill(&custom.join("skill/custom"), "custom");
    put(
        &custom.join("commands/check.md"),
        "---\ndescription: Check\n---\nRun checks",
    );
    let roots = ProcessRoots {
        environ: Some(vec![format!("OPENCODE_CONFIG_DIR={}", custom.display())]),
        ..Default::default()
    };
    let home_s = s(&f.home);
    let commands = pane_commands(Some("opencode"), None, &home_s, roots, None, None);
    let names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, vec!["check", "custom", "customize-opencode"]);
}

// 6. stops walking a command folder whose sibling links fan out, within the skill walk's bound
#[test]
fn stops_walking_a_command_folder_whose_sibling_links_fan_out_within_the_skill_walks_bound() {
    let f = fixture();
    let custom = f.root.join("custom");
    put(
        &custom.join("commands/check.md"),
        "---\ndescription: Check\n---\nRun checks",
    );
    let levels = 24;
    for level in 0..levels {
        fs::create_dir_all(custom.join(format!("commands/lattice/d{level}"))).unwrap();
    }
    for level in 0..(levels - 1) {
        for link in ["a", "b"] {
            symlink(
                custom.join(format!("commands/lattice/d{}", level + 1)),
                custom.join(format!("commands/lattice/d{level}/{link}")),
            )
            .unwrap();
        }
    }
    symlink(
        custom.join("commands/lattice/d0"),
        custom.join("commands/fan"),
    )
    .unwrap();
    let roots = ProcessRoots {
        environ: Some(vec![format!("OPENCODE_CONFIG_DIR={}", custom.display())]),
        ..Default::default()
    };
    let home_s = s(&f.home);
    let commands = pane_commands(Some("opencode"), None, &home_s, roots, None, None);
    assert!(commands.iter().any(|r| r.name == "check"));
}

// 7. takes a bounded number of command files from links that name one file under many paths
#[test]
fn takes_a_bounded_number_of_command_files_from_links_that_name_one_file_under_many_paths() {
    let f = fixture();
    let custom = f.root.join("custom");
    let lattice = custom.join("commands/lattice");
    let levels = 12;
    for level in 0..levels {
        fs::create_dir_all(lattice.join(format!("d{level}"))).unwrap();
    }
    for level in 0..(levels - 1) {
        for link in ["a", "b"] {
            symlink(
                lattice.join(format!("d{}", level + 1)),
                lattice.join(format!("d{level}/{link}")),
            )
            .unwrap();
        }
    }
    let shared = f.root.join("shared.md");
    fs::write(
        &shared,
        format!("---\ndescription: Shared\n---\n{}", "x".repeat(64 * 1024)),
    )
    .unwrap();
    for file in 0..32 {
        symlink(&shared, lattice.join(format!("d{}/c{file}.md", levels - 1))).unwrap();
    }
    let roots = ProcessRoots {
        environ: Some(vec![format!("OPENCODE_CONFIG_DIR={}", custom.display())]),
        ..Default::default()
    };
    let home_s = s(&f.home);
    let commands = pane_commands(Some("opencode"), None, &home_s, roots, None, None);
    let count = commands
        .iter()
        .filter(|r| r.name.starts_with("lattice/"))
        .count();
    assert!(count <= MAX_COMMAND_FILES);
}

// 8. rejects invalid metadata without falling back to directory names
#[test]
fn rejects_invalid_metadata_without_falling_back_to_directory_names() {
    let f = fixture();
    let long_desc = format!("\"{}\"", "x".repeat(1025));
    let long_name = "a".repeat(65);
    let long_name_json = format!("\"{long_name}\"");
    let cases: Vec<(&str, &str, &str)> = vec![
        ("mismatch", "\"different\"", "\"Description\""),
        ("missing", "null", "\"Description\""),
        ("Upper", "\"Upper\"", "\"Description\""),
        ("bad--name", "\"bad--name\"", "\"Description\""),
        ("long-description", "\"long-description\"", &long_desc),
        ("not-string", "\"not-string\"", "7"),
        (&long_name, &long_name_json, "\"Description\""),
    ];
    for (directory, name_json, desc_json) in cases {
        skill_json(
            &f.config.join("skills").join(directory),
            name_json,
            desc_json,
            "",
        );
    }
    let ok_name = "a".repeat(64);
    let ok_desc = format!("\"{}\"", "x".repeat(1024));
    skill_json(
        &f.config.join("skills").join(&ok_name),
        &format!("\"{ok_name}\""),
        &ok_desc,
        "",
    );
    let home_s = s(&f.home);
    let commands = pane_commands(
        Some("opencode"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, vec![ok_name.as_str(), "customize-opencode"]);
}

// 9. lists a v1 skill that has only a string name, with an empty description
#[test]
fn lists_a_v1_skill_that_has_only_a_string_name_with_an_empty_description() {
    let f = fixture();
    put(
        &f.config.join("skills/bare/SKILL.md"),
        "---\nname: bare\n---\nBody\n",
    );
    put(
        &f.config.join("skills/blank/SKILL.md"),
        "---\nname: blank\ndescription: \"  \"\n---\nBody\n",
    );
    let home_s = s(&f.home);
    let commands = pane_commands(
        Some("opencode"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let rows: Vec<(&str, &str)> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill && r.origin == Some(CommandOrigin::User))
        .map(|r| (r.name.as_str(), r.description.as_str()))
        .collect();
    assert_eq!(rows, vec![("bare", ""), ("blank", "")]);
}

// 10. merges JSONC and markdown commands and lets commands win over skills
#[test]
fn merges_jsonc_and_markdown_commands_and_lets_commands_win_over_skills() {
    let f = fixture();
    put(
        &f.config.join("opencode.json"),
        &serde_json::json!({
            "command": {
                "user": { "template": "x", "description": "User" },
                "collision": { "template": "x" },
                "invalid": { "description": "No template" }
            }
        })
        .to_string(),
    );
    put(
        &f.repo.join("opencode.jsonc"),
        "{\n  // a URL and comment-like text inside a string remain intact\n  \"command\": { \"json-command\": { \"template\": \"https://example.com/*x*/,\", \"description\": \"JSON\", }, },\n}",
    );
    put(
        &f.repo.join(".opencode/commands/collision.md"),
        "---\ndescription: Project command\n---\nBody",
    );
    put(
        &f.config.join("commands/markdown.md"),
        "---\ndescription: >-\n  First sentence.\n  More detail.\n---\nBody",
    );
    put(&f.config.join("opencode.jsonc"), "malformed");
    for name in ["collision", "init"] {
        skill(&f.config.join("skills").join(name), name);
    }
    let cwd_s = s(&f.cwd);
    let home_s = s(&f.home);
    let commands = pane_commands(
        Some("opencode"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let custom: Vec<(&str, CommandSource)> = commands
        .iter()
        .filter(|r| matches!(r.source, CommandSource::User | CommandSource::Project))
        .map(|r| (r.name.as_str(), r.source))
        .collect();
    assert_eq!(
        custom,
        vec![
            ("collision", CommandSource::Project),
            ("json-command", CommandSource::Project),
            ("markdown", CommandSource::User),
            ("user", CommandSource::User),
        ]
    );
    assert_eq!(commands.iter().filter(|r| r.name == "collision").count(), 1);
    assert_eq!(
        commands
            .iter()
            .find(|r| r.name == "markdown")
            .unwrap()
            .description,
        "First sentence. More detail."
    );
    assert_eq!(
        commands.iter().find(|r| r.name == "init").unwrap().source,
        CommandSource::Builtin
    );
}

// 11. lists every command the pinned v1 TUI registers, once, in the terminal group where only the TUI can run it
#[test]
fn lists_every_command_the_pinned_v1_tui_registers_once() {
    let f = fixture();
    let pinned_v1_slash = [
        "sessions",
        "new",
        "workspaces",
        "models",
        "agents",
        "mcps",
        "variants",
        "connect",
        "org",
        "status",
        "update",
        "debug",
        "themes",
        "help",
        "exit",
        "editor",
        "skills",
        "warp",
        "move",
        "diff",
        "rename",
        "timeline",
        "fork",
        "compact",
        "undo",
        "redo",
        "timestamps",
        "thinking",
        "copy",
        "export",
        "init",
        "review",
    ];
    let home_s = s(&f.home);
    let rows: Vec<_> = pane_commands(
        Some("opencode"),
        None,
        &home_s,
        ProcessRoots::default(),
        Some("1.19.3"),
        None,
    )
    .into_iter()
    .filter(|r| r.source == CommandSource::Builtin)
    .collect();
    let missing: Vec<_> = pinned_v1_slash
        .iter()
        .filter(|&&n| !rows.iter().any(|r| r.name == n))
        .collect();
    assert!(missing.is_empty());
    let mut actual_names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    actual_names.sort();
    let mut expected_names: Vec<&str> = pinned_v1_slash.to_vec();
    expected_names.sort();
    assert_eq!(actual_names, expected_names);
    for name in [
        "rename",
        "timeline",
        "fork",
        "copy",
        "export",
        "thinking",
        "timestamps",
        "org",
        "warp",
        "workspaces",
    ] {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        assert_eq!(row.visibility, Some(CommandVisibility::Terminal));
        assert_eq!(
            row.forms,
            Some(vec![CommandForm::bare(CommandInteraction::Terminal)])
        );
    }
    assert!(
        rows.iter()
            .all(|r| r.provenance.as_ref().is_some_and(|p| p.verified))
    );
}

// 12. reads command/ and commands/ recursively with nested names, dot directories and symlinked files
#[test]
fn reads_command_and_commands_recursively_with_nested_names_dot_directories_and_symlinked_files() {
    let f = fixture();
    put(
        &f.repo.join(".opencode/commands/team/check.md"),
        "---\ndescription: Team check\n---\nRun",
    );
    put(
        &f.repo.join(".opencode/command/legacy.md"),
        "---\ndescription: Legacy\n---\nRun",
    );
    put(
        &f.config.join("commands/.private/note.md"),
        "---\ndescription: Note\n---\nRun",
    );
    put(&f.config.join("commands/deep/er/leaf.md"), "Leaf prompt");
    put(&f.config.join("commands/README.txt"), "not a command");
    let src = opencode::source();
    let rows = by_name(
        src.discover(&ctx(&f, None, vec![]))
            .into_iter()
            .filter(|r| matches!(r.source, CommandSource::User | CommandSource::Project))
            .collect(),
        |r| &r.name,
    );
    let actual: Vec<(&str, CommandSource, &str)> = rows
        .iter()
        .map(|r| (r.name.as_str(), r.source, r.description.as_str()))
        .collect();
    assert_eq!(
        actual,
        vec![
            (".private/note", CommandSource::User, "Note"),
            ("deep/er/leaf", CommandSource::User, "Leaf prompt"),
            ("legacy", CommandSource::Project, "Legacy"),
            ("team/check", CommandSource::Project, "Team check"),
        ]
    );
}

// 13. selects the v1 shape for a missing, unreadable or 1.x version
#[test]
fn selects_the_v1_shape_for_a_missing_unreadable_or_1_x_version() {
    let f = fixture();
    skill(&f.config.join("skills/plain"), "plain");
    let src = opencode::source();
    for version in [None, Some("garbage"), Some("1.19.3")] {
        let rows = src.discover(&ctx(&f, version, vec![]));
        assert_eq!(
            rows.iter().find(|r| r.name == "plain").unwrap().trigger,
            None
        );
        assert!(
            rows.iter()
                .any(|r| r.source == CommandSource::Builtin && r.name == "move")
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.source == CommandSource::Builtin && r.name == "open")
        );
    }
}

// 14. honors XDG_CONFIG_HOME for the config directory
#[test]
fn honors_xdg_config_home_for_the_config_directory() {
    let f = fixture();
    let xdg = f.root.join("xdg");
    skill(&xdg.join("opencode/skills/from-xdg"), "from-xdg");
    skill(&f.config.join("skills/from-home"), "from-home");
    let src = opencode::source();
    let rows = src.discover(&ctx(
        &f,
        None,
        vec![format!("XDG_CONFIG_HOME={}", xdg.display())],
    ));
    let names: Vec<&str> = rows
        .iter()
        .filter(|r| r.origin == Some(CommandOrigin::User))
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, vec!["from-xdg"]);
}

// 15. offers the six former exclusions as terminal-bound and marks pickers terminal, undo and redo none
#[test]
fn offers_the_six_former_exclusions_as_terminal_bound_and_marks_pickers_terminal_undo_and_redo_none()
 {
    let src = opencode::source();
    let mut tb = src.terminal_bound.clone();
    tb.sort();
    assert_eq!(
        tb,
        vec![
            "agents", "connect", "editor", "sessions", "skills", "themes"
        ]
    );
    for name in &src.terminal_bound {
        assert!(src.builtins.contains(name));
    }
    for name in [
        "models", "variants", "mcps", "agents", "connect", "sessions", "themes", "skills",
        "editor", "status", "debug", "help", "diff",
    ] {
        assert_eq!(
            src.forms.get(name),
            Some(&vec![CommandForm::bare(CommandInteraction::Terminal)])
        );
    }
    for name in ["undo", "redo"] {
        assert_eq!(
            src.forms.get(name),
            Some(&vec![CommandForm::bare(CommandInteraction::None)])
        );
    }
    assert_eq!(src.pin, Some(PinVersion::Multiple(&["1.19.3", "2.0.32"])));
}

// 16. lists every former exclusion with visibility terminal and rows from a scan unverified
#[test]
fn lists_every_former_exclusion_with_visibility_terminal_and_rows_from_a_scan_unverified() {
    let f = fixture();
    skill(&f.config.join("skills/plain"), "plain");
    let home_s = s(&f.home);
    let rows = pane_commands(
        Some("opencode"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    for name in [
        "agents", "connect", "editor", "sessions", "skills", "themes",
    ] {
        assert_eq!(
            rows.iter().find(|r| r.name == name).unwrap().visibility,
            Some(CommandVisibility::Terminal)
        );
    }
    assert_eq!(
        rows.iter().find(|r| r.name == "models").unwrap().visibility,
        Some(CommandVisibility::Offered)
    );
    assert_eq!(
        rows.iter().find(|r| r.name == "plain").unwrap().provenance,
        Some(CommandProvenance {
            transport: CommandTransport::Scan,
            verified: false,
        })
    );
}

const V2: &str = "2.0.32";

// 17. verifies the builtins both TUIs share on a v2 pane as on a v1 one
#[test]
fn verifies_the_builtins_both_tuis_share_on_a_v2_pane_as_on_a_v1_one() {
    let f = fixture();
    let home_s = s(&f.home);
    let verified = |v: &str| {
        pane_commands(
            Some("opencode"),
            None,
            &home_s,
            ProcessRoots::default(),
            Some(v),
            None,
        )
        .into_iter()
        .find(|r| r.name == "models")
        .and_then(|r| r.provenance)
        .map(|p| p.verified)
    };
    assert_eq!(verified(V2), Some(true));
    assert_eq!(verified("1.19.9"), Some(true));
    assert_eq!(verified("2.1.0"), Some(false));
    assert_eq!(verified("1.20.0"), Some(false));
}

// 18. gives skills the @ trigger and the id the path derives
#[test]
fn gives_skills_the_at_trigger_and_the_id_the_path_derives() {
    let f = fixture();
    put(
        &f.config.join("skills/git-release/SKILL.md"),
        "---\nname: Git Release\ndescription: Release\n---\nBody",
    );
    put(
        &f.config.join("skills/teams/release/SKILL.md"),
        "---\nname: Team Release\n---\nBody",
    );
    put(
        &f.config.join("skills/review.md"),
        "---\ndescription: Loose\n---\nBody",
    );
    put(
        &f.config.join("skills/nested/ignored.md"),
        "---\ndescription: Not at the root\n---\nBody",
    );
    put(
        &f.repo.join(".opencode/skills/SKILL.md"),
        "---\ndescription: Root file\n---\nBody",
    );
    let src = opencode::source();
    let rows = by_name(
        src.discover(&ctx(&f, Some(V2), vec![]))
            .into_iter()
            .filter(|r| {
                r.source == CommandSource::Skill && r.origin != Some(CommandOrigin::Bundled)
            })
            .collect(),
        |r| &r.name,
    );
    let actual: Vec<(&str, &str, Option<CommandTrigger>, Option<CommandOrigin>)> = rows
        .iter()
        .map(|r| (r.name.as_str(), r.description.as_str(), r.trigger, r.origin))
        .collect();
    assert_eq!(
        actual,
        vec![
            (
                "git-release",
                "Release",
                Some(CommandTrigger::At),
                Some(CommandOrigin::User)
            ),
            (
                "release",
                "",
                Some(CommandTrigger::At),
                Some(CommandOrigin::User)
            ),
            (
                "review",
                "Loose",
                Some(CommandTrigger::At),
                Some(CommandOrigin::User)
            ),
            (
                "SKILL",
                "Root file",
                Some(CommandTrigger::At),
                Some(CommandOrigin::Project)
            ),
        ]
    );
}

// 19. does not validate v2 skill ids the way v1 does and lets the later source win
#[test]
fn does_not_validate_v2_skill_ids_the_way_v1_does_and_lets_the_later_source_win() {
    let f = fixture();
    put(
        &f.home.join(".claude/skills/Mixed_Case/SKILL.md"),
        "---\nname: other\ndescription: Claude\n---\n",
    );
    put(
        &f.home.join(".agents/skills/dup/SKILL.md"),
        "---\ndescription: agents\n---\n",
    );
    put(
        &f.config.join("skills/dup/SKILL.md"),
        "---\ndescription: config\n---\n",
    );
    let src = opencode::source();
    let rows = by_name(
        src.discover(&ctx(&f, Some(V2), vec![]))
            .into_iter()
            .filter(|r| {
                r.source == CommandSource::Skill && r.origin != Some(CommandOrigin::Bundled)
            })
            .collect(),
        |r| &r.name,
    );
    let actual: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (r.name.as_str(), r.description.as_str()))
        .collect();
    assert_eq!(actual, vec![("dup", "config"), ("Mixed_Case", "Claude")]);
}

// 20. reads plural commands plus the legacy singular directory and the commands JSON key
#[test]
fn reads_plural_commands_plus_the_legacy_singular_directory_and_the_commands_json_key() {
    let f = fixture();
    put(
        &f.repo.join(".opencode/commands/team/review.md"),
        "---\ndescription: Team\n---\nBody",
    );
    put(
        &f.repo.join(".opencode/command/old.md"),
        "---\ndescription: Old\n---\nBody",
    );
    put(
        &f.repo.join("opencode.jsonc"),
        &serde_json::json!({
            "commands": { "audit": { "template": "x", "description": "Audit" } },
            "command": { "v1only": { "template": "x" } }
        })
        .to_string(),
    );
    let src = opencode::source();
    let mut names: Vec<String> = src
        .discover(&ctx(&f, Some(V2), vec![]))
        .into_iter()
        .filter(|r| r.source == CommandSource::Project)
        .map(|r| r.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["audit", "old", "team/review"]);
}

// 21. keeps a skill named like a command: @skills and /commands do not collide
#[test]
fn keeps_a_skill_named_like_a_command_at_skills_and_slash_commands_do_not_collide() {
    let f = fixture();
    put(&f.repo.join(".opencode/commands/audit.md"), "Body");
    skill(&f.config.join("skills/audit"), "audit");
    let src = opencode::source();
    let mut sources: Vec<CommandSource> = src
        .discover(&ctx(&f, Some(V2), vec![]))
        .into_iter()
        .filter(|r| r.name == "audit")
        .map(|r| r.source)
        .collect();
    sources.sort_by_key(|s| format!("{s:?}"));
    assert_eq!(sources, vec![CommandSource::Project, CommandSource::Skill]);
}

// 22. lists v2 builtins through paneCommands with move gone and provenance verified at 2.0.x
#[test]
fn lists_v2_builtins_through_pane_commands_with_move_gone_and_provenance_verified_at_2_0_x() {
    let f = fixture();
    let home_s = s(&f.home);
    let rows: Vec<_> = pane_commands(
        Some("opencode"),
        None,
        &home_s,
        ProcessRoots::default(),
        Some(V2),
        None,
    )
    .into_iter()
    .filter(|r| r.source == CommandSource::Builtin)
    .collect();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    assert!(!names.contains(&"move"));
    for expected in [
        "open",
        "cd",
        "clear",
        "reload",
        "pair",
        "stats",
        "terminal",
        "highlights",
        "btw",
        "agents",
    ] {
        assert!(names.contains(&expected), "missing {expected}");
    }
    assert_eq!(
        rows.iter().find(|r| r.name == "open").unwrap().provenance,
        Some(CommandProvenance {
            transport: CommandTransport::Static,
            verified: true,
        })
    );
    assert_eq!(
        pane_commands(
            Some("opencode"),
            None,
            &home_s,
            ProcessRoots::default(),
            Some("1.19.3"),
            None
        )
        .into_iter()
        .find(|r| r.name == "move")
        .unwrap()
        .provenance,
        Some(CommandProvenance {
            transport: CommandTransport::Static,
            verified: true,
        })
    );
    assert_eq!(
        pane_commands(
            Some("opencode"),
            None,
            &home_s,
            ProcessRoots::default(),
            None,
            None
        )
        .into_iter()
        .find(|r| r.name == "move")
        .unwrap()
        .provenance,
        Some(CommandProvenance {
            transport: CommandTransport::Static,
            verified: false,
        })
    );
    assert!(
        pane_commands(
            Some("opencode"),
            None,
            &home_s,
            ProcessRoots::default(),
            None,
            None
        )
        .into_iter()
        .find(|r| r.name == "open")
        .is_none()
    );
}

// 23. lists every command the pinned v2 TUI registers
#[test]
fn lists_every_command_the_pinned_v2_tui_registers() {
    let pinned_v2_slash = [
        "sessions",
        "new",
        "clear",
        "open",
        "models",
        "agents",
        "mcps",
        "variants",
        "connect",
        "highlights",
        "settings",
        "status",
        "update",
        "pair",
        "restart",
        "reload",
        "debug",
        "themes",
        "help",
        "exit",
        "cd",
        "editor",
        "skills",
        "worktrees",
        "terminal",
        "btw",
        "diff",
        "plugins",
        "stats",
        "rename",
        "timeline",
        "fork",
        "compact",
        "undo",
        "redo",
        "copy",
        "export",
    ];
    let src = opencode::source();
    let f = fixture();
    let mut names: HashSet<String> = src
        .discover(&ctx(&f, Some(V2), vec![]))
        .into_iter()
        .filter(|r| r.source == CommandSource::Builtin)
        .map(|r| r.name)
        .collect();
    for b in &src.builtins {
        names.insert(b.clone());
    }
    let missing: Vec<_> = pinned_v2_slash
        .iter()
        .filter(|&&n| !names.contains(n))
        .collect();
    assert!(missing.is_empty());

    let home_s = s(&f.home);
    let pane = pane_commands(
        Some("opencode"),
        None,
        &home_s,
        ProcessRoots::default(),
        Some(V2),
        None,
    );
    let pane_names: Vec<&str> = pane.iter().map(|r| r.name.as_str()).collect();
    for n in pinned_v2_slash {
        assert!(pane_names.contains(&n), "missing {n}");
    }
    assert_eq!(
        pane.iter().find(|r| r.name == "settings").unwrap().forms,
        Some(vec![CommandForm::bare(CommandInteraction::Terminal)])
    );
}

// 24. emits the v2-only builtins with their forms and no v1-only ones
#[test]
fn emits_the_v2_only_builtins_with_their_forms_and_no_v1_only_ones() {
    let f = fixture();
    let src = opencode::source();
    let rows: Vec<_> = src
        .discover(&ctx(&f, Some(V2), vec![]))
        .into_iter()
        .filter(|r| r.source == CommandSource::Builtin)
        .collect();
    let mut names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "btw",
            "cd",
            "clear",
            "compact",
            "copy",
            "export",
            "fork",
            "highlights",
            "open",
            "pair",
            "plugins",
            "reload",
            "rename",
            "restart",
            "settings",
            "stats",
            "terminal",
            "timeline",
            "update",
            "worktrees",
        ]
    );
    assert_eq!(
        rows.iter().find(|r| r.name == "btw").unwrap().forms,
        Some(vec![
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
    assert!(rows.iter().all(|r| {
        r.provenance
            .as_ref()
            .is_some_and(|p| p.transport == CommandTransport::Static && p.verified)
    }));
    let rows_2_1: Vec<_> = src
        .discover(&ctx(&f, Some("2.1.0"), vec![]))
        .into_iter()
        .filter(|r| r.source == CommandSource::Builtin)
        .collect();
    assert!(
        rows_2_1
            .iter()
            .all(|r| r.provenance.as_ref().is_some_and(|p| !p.verified))
    );
}

// 25. lists a skill reached through a symlinked alias root once, identified by its real file, in v1 and v2
#[test]
fn lists_a_skill_reached_through_a_symlinked_alias_root_once_in_v1_and_v2() {
    let f = fixture();
    skill(&f.config.join("skills/aliased"), "aliased");
    fs::create_dir_all(f.home.join(".agents")).unwrap();
    symlink(f.config.join("skills"), f.home.join(".agents/skills")).unwrap();
    let expected_id = fs::canonicalize(f.config.join("skills/aliased/SKILL.md"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let home_s = s(&f.home);
    for version in [None, Some("2.0.32")] {
        let rows: Vec<_> = pane_commands(
            Some("opencode"),
            None,
            &home_s,
            ProcessRoots::default(),
            version,
            None,
        )
        .into_iter()
        .filter(|r| r.name == "aliased")
        .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, CommandSource::Skill);
        assert_eq!(rows[0].id.as_deref(), Some(expected_id.as_str()));
    }
}
