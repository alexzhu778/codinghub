use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use ovis_skills_scanner::claude::{claude_command_names, comparable_name, source};
use ovis_skills_scanner::{
    AgentCommandContext, CommandForm, CommandInteraction, CommandOrigin, CommandShadows,
    CommandSource, CommandVisibility, PinVersion, ProcessRoots, SlashCommand, pane_commands,
};
use serde_json::json;
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    repo: PathBuf,
    cwd: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().to_path_buf();
    let repo = home.join("repo");
    let cwd = repo.join("app");
    fs::create_dir_all(repo.join(".git")).expect("mkdir");
    fs::create_dir_all(&cwd).expect("mkdir");
    Fixture {
        _dir: dir,
        home,
        repo,
        cwd,
    }
}

fn put(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, text).expect("write");
}

fn skill(root: &Path, name: &str, fields: &str, body: &str) {
    put(
        &root.join(name).join("SKILL.md"),
        &format!("---\n{fields}\n---\n{body}\n"),
    );
}

fn skill_default(root: &Path, name: &str) {
    skill(root, name, "", "Probe skill");
}

fn ctx(home: &Path, cwd: &Path, environ: Option<Vec<String>>) -> AgentCommandContext {
    AgentCommandContext {
        home: home.to_string_lossy().into_owned(),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        repo_root: None,
        env: environ,
        roots: ProcessRoots::default(),
        version: None,
        server_env: Some(HashMap::new()),
    }
}

fn found(home: &Path, cwd: &Path) -> Vec<SlashCommand> {
    source()
        .discover(&ctx(home, cwd, None))
        .into_iter()
        .filter(|c| c.source != CommandSource::Builtin)
        .collect()
}

fn with_bundled(home: &Path, cwd: &Path) -> Vec<SlashCommand> {
    source().discover(&ctx(home, cwd, None))
}

fn real(path: &Path) -> String {
    fs::canonicalize(path)
        .expect("canonicalize")
        .to_string_lossy()
        .into_owned()
}

// loads personal and nearest ancestor skills before commands, without descendants
#[test]
fn loads_personal_and_nearest_ancestor_skills_before_commands_without_descendants() {
    let f = fixture();
    skill(
        &f.home.join(".claude/skills"),
        "shared",
        "description: Personal",
        "Probe skill",
    );
    skill(
        &f.repo.join(".claude/skills"),
        "shared",
        "description: Project",
        "Probe skill",
    );
    skill_default(&f.repo.join(".claude/skills"), "parent");
    skill(
        &f.cwd.join(".claude/skills"),
        "local",
        "name: renamed",
        "Probe skill",
    );
    skill(
        &f.cwd.join(".claude/skills"),
        "hidden",
        "user-invocable: false",
        "Probe skill",
    );
    skill_default(&f.cwd.join("sub/.claude/skills"), "deep");
    put(&f.home.join(".claude/commands/shared.md"), "Legacy command");
    put(&f.repo.join(".claude/commands/team/check.md"), "Check");

    let commands: Vec<SlashCommand> = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source != CommandSource::Builtin)
    .collect();

    assert_eq!(commands.len(), 4);
    assert_eq!(commands[0].name, "parent");
    assert_eq!(commands[0].description, "Probe skill");
    assert_eq!(commands[0].source, CommandSource::Skill);
    assert_eq!(commands[0].origin, Some(CommandOrigin::Project));
    assert_eq!(
        commands[0].id.as_deref(),
        Some(real(&f.repo.join(".claude/skills/parent/SKILL.md")).as_str())
    );

    assert_eq!(commands[1].name, "renamed");
    assert_eq!(commands[1].origin, Some(CommandOrigin::Project));
    assert_eq!(
        commands[1].id.as_deref(),
        Some(real(&f.cwd.join(".claude/skills/local/SKILL.md")).as_str())
    );

    assert_eq!(commands[2].name, "shared");
    assert_eq!(commands[2].description, "Personal");
    assert_eq!(commands[2].origin, Some(CommandOrigin::User));
    assert_eq!(
        commands[2].id.as_deref(),
        Some(real(&f.home.join(".claude/skills/shared/SKILL.md")).as_str())
    );

    assert_eq!(commands[3].name, "team:check");
    assert_eq!(commands[3].description, "Check");
    assert_eq!(commands[3].source, CommandSource::Project);
    assert_eq!(
        commands[3].id.as_deref(),
        Some(real(&f.repo.join(".claude/commands/team/check.md")).as_str())
    );
}

// honors the process config directory for synced skills, plugins and commands
#[test]
fn honors_the_process_config_directory_for_synced_skills_plugins_and_commands() {
    let f = fixture();
    let config = f.home.join("custom");
    let plugin = f.home.join("plugin");
    skill_default(&f.home.join(".claude/skills"), "wrong-home");
    skill_default(&config.join("skills/synced"), "probe-skill");
    skill(
        &plugin.join("skills"),
        "folder",
        "name: named",
        "Probe skill",
    );
    skill(
        &plugin.join("skills"),
        "hidden",
        "user-invocable: false",
        "Probe skill",
    );
    put(&plugin.join("commands/check.md"), "Check");
    put(&config.join("commands/local.md"), "Local");
    put(
        &config.join("settings.json"),
        &json!({ "enabledPlugins": { "tools@market": true, "off@market": false } }).to_string(),
    );
    put(
        &config.join("plugins/installed_plugins.json"),
        &json!({ "plugins": { "tools@market": [{ "installPath": plugin }], "off@market": [{ "installPath": plugin }] } }).to_string(),
    );

    let commands: Vec<SlashCommand> = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots {
            environ: Some(vec![format!("CLAUDE_CONFIG_DIR={}", config.display())]),
            ..Default::default()
        },
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source != CommandSource::Builtin)
    .collect();

    assert_eq!(commands.len(), 4);
    assert_eq!(commands[0].name, "local");
    assert_eq!(commands[0].source, CommandSource::User);
    assert_eq!(commands[1].name, "probe-skill");
    assert_eq!(commands[1].origin, Some(CommandOrigin::User));
    assert_eq!(commands[2].name, "tools:check");
    assert_eq!(commands[2].source, CommandSource::Plugin);
    assert_eq!(commands[3].name, "tools:named");
    assert_eq!(commands[3].origin, Some(CommandOrigin::Plugin));
}

// falls back only to the main checkout when a linked worktree has no skill roots
#[test]
fn falls_back_only_to_the_main_checkout_when_a_linked_worktree_has_no_skill_roots() {
    let f = fixture();
    let worktree = f.home.join("linked");
    let sibling = f.home.join("sibling");
    let gitdir = f.repo.join(".git/worktrees/linked");
    put(
        &worktree.join(".git"),
        &format!("gitdir: {}\n", gitdir.display()),
    );
    put(&gitdir.join("commondir"), "../..\n");
    skill_default(&f.repo.join(".claude/skills"), "main");
    skill_default(&sibling.join(".claude/skills"), "untracked-sibling");
    fs::create_dir_all(worktree.join(".claude/skills")).expect("mkdir");

    let skills1: Vec<String> = pane_commands(
        Some("claude"),
        Some(&worktree.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source == CommandSource::Skill)
    .map(|c| c.name)
    .collect();
    assert_eq!(skills1, vec!["main"]);

    skill_default(&worktree.join(".claude/skills"), "own");
    let skills2: Vec<String> = pane_commands(
        Some("claude"),
        Some(&worktree.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source == CommandSource::Skill)
    .map(|c| c.name)
    .collect();
    assert_eq!(skills2, vec!["own"]);
}

// offers the current reference's names, drops removed ones and keeps review as code-review's alias
#[test]
fn offers_the_current_references_names_drops_removed_ones_and_keeps_review_alias() {
    let f = fixture();
    let s = source();
    let names: HashSet<String> = s
        .builtins
        .iter()
        .cloned()
        .chain(with_bundled(&f.home, &f.cwd).into_iter().map(|c| c.name))
        .collect();
    for name in [
        "agents",
        "heapdump",
        "setup-bedrock",
        "setup-vertex",
        "code-review",
        "review",
        "config",
        "theme",
        "batch",
        "loop",
    ] {
        assert!(names.contains(name), "missing {name}");
    }
    for name in ["pr-comments", "vim", "ultraplan"] {
        assert!(!names.contains(name), "unexpected {name}");
    }
    assert_eq!(
        s.builtins.iter().collect::<HashSet<_>>().len(),
        s.builtins.len()
    );
    assert_eq!(s.forms.get("review"), s.forms.get("code-review"));
    assert!(
        s.descriptions
            .get("review")
            .unwrap()
            .contains("/code-review")
    );
    assert_eq!(s.pin, Some(PinVersion::Single("2.1.301")));
    assert!(s.skills_override_builtins);
}

// offers every screen Chat cannot see through as terminal-bound and marks exactly the menu-hidden four
#[test]
fn offers_every_screen_chat_cannot_see_through_as_terminal_bound_and_marks_hidden_four() {
    let s = source();
    let mut tb = s.terminal_bound.clone();
    tb.sort();
    assert_eq!(
        tb,
        vec![
            "add-dir",
            "artifacts",
            "auto-mode-setup",
            "autofix-pr",
            "bug",
            "cd",
            "chrome",
            "config",
            "copy",
            "cost",
            "design-login",
            "desktop",
            "diff",
            "feedback",
            "help",
            "hooks",
            "ide",
            "import",
            "install-github-app",
            "install-slack-app",
            "keybindings",
            "login",
            "logout",
            "mcp",
            "memory",
            "mobile",
            "passes",
            "permissions",
            "plugin",
            "powerup",
            "privacy-settings",
            "radio",
            "rate-limit-options",
            "remote-control",
            "remote-env",
            "resume",
            "sandbox",
            "scroll-speed",
            "skill-doctor",
            "skills",
            "stats",
            "status",
            "stickers",
            "tasks",
            "teleport",
            "terminal-setup",
            "theme",
            "ultrareview",
            "upgrade",
            "usage",
            "usage-credits",
            "voice",
            "web-setup",
            "workflows",
        ]
    );
    for name in &s.terminal_bound {
        assert!(s.builtins.contains(name));
    }
    let mut hidden = s.agent_hidden.clone();
    hidden.sort();
    assert_eq!(
        hidden,
        vec!["agents", "heapdump", "setup-bedrock", "setup-vertex"]
    );
    for name in &s.agent_hidden {
        assert!(s.builtins.contains(name));
    }
}

// describes the forms the block names and leaves the rest unannotated
#[test]
fn describes_the_forms_the_block_names_and_leaves_the_rest_unannotated() {
    let s = source();
    assert_eq!(
        s.forms.get("model").unwrap(),
        &vec![
            CommandForm::bare_dialog("claude-model"),
            CommandForm::other(CommandInteraction::None)
        ]
    );
    assert_eq!(
        s.forms.get("effort").unwrap(),
        &vec![
            CommandForm::bare_dialog("claude-effort"),
            CommandForm::other(CommandInteraction::None)
        ]
    );
    assert_eq!(
        s.forms.get("goal").unwrap(),
        &vec![
            CommandForm::bare_dialog("claude-goal"),
            CommandForm::sub("clear", CommandInteraction::None),
            CommandForm::other(CommandInteraction::None),
        ]
    );
    assert_eq!(
        s.forms.get("plan").unwrap(),
        &vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::sub("open", CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ]
    );
    assert_eq!(s.forms.len(), 12);
    let f = fixture();
    let known: HashSet<String> = s
        .builtins
        .iter()
        .cloned()
        .chain(with_bundled(&f.home, &f.cwd).into_iter().map(|c| c.name))
        .collect();
    for name in s.forms.keys() {
        assert!(known.contains(name));
    }
}

// hides skills with user-invocable off in any spelling the frontmatter accepts
#[test]
fn hides_skills_with_user_invocable_off_in_any_spelling() {
    let f = fixture();
    let root = f.cwd.join(".claude/skills");
    skill_default(&root, "plain");
    for (name, val) in [("a", "false"), ("b", "no"), ("c", "Off"), ("d", "0")] {
        skill(
            &root,
            name,
            &format!("user-invocable: {val}"),
            "Probe skill",
        );
    }
    skill(&root, "e", "user-invocable: true", "Probe skill");
    let mut names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    names.sort();
    assert_eq!(names, vec!["e", "plain"]);
}

// drops a skill whose skillOverrides entry is off, in any settings scope, and brings it back when removed
#[test]
fn drops_a_skill_whose_skill_overrides_entry_is_off_and_brings_it_back() {
    let f = fixture();
    skill_default(&f.home.join(".claude/skills"), "deploy");
    skill_default(&f.home.join(".claude/skills"), "keep");
    skill_default(&f.home.join(".claude/skills"), "user-only");
    skill_default(&f.repo.join(".claude/skills"), "project-off");
    put(&f.home.join(".claude/commands/legacy.md"), "Legacy");

    let names = || -> Vec<String> {
        let mut v: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
        v.sort();
        v
    };
    assert_eq!(
        names(),
        vec!["deploy", "keep", "legacy", "project-off", "user-only"]
    );

    put(
        &f.home.join(".claude/settings.json"),
        &json!({ "skillOverrides": { "deploy": "off", "user-only": "user-invocable-only", "legacy": "off" } }).to_string(),
    );
    put(
        &f.repo.join(".claude/settings.local.json"),
        &json!({ "skillOverrides": { "project-off": "off" } }).to_string(),
    );
    assert_eq!(names(), vec!["keep", "user-only"]);

    put(
        &f.repo.join(".claude/settings.local.json"),
        &json!({ "skillOverrides": { "deploy": "on" } }).to_string(),
    );
    assert_eq!(names(), vec!["deploy", "keep", "project-off", "user-only"]);

    fs::remove_file(f.home.join(".claude/settings.json")).expect("rm");
    fs::remove_file(f.repo.join(".claude/settings.local.json")).expect("rm");
    assert_eq!(
        names(),
        vec!["deploy", "keep", "legacy", "project-off", "user-only"]
    );
}

// leaves plugin skills alone when skillOverrides names them
#[test]
fn leaves_plugin_skills_alone_when_skill_overrides_names_them() {
    let f = fixture();
    let plugin = f.home.join("plugin");
    skill_default(&plugin.join("skills"), "review");
    put(
        &f.home.join(".claude/settings.json"),
        &json!({ "enabledPlugins": { "tools@market": true }, "skillOverrides": { "review": "off" } }).to_string(),
    );
    put(
        &f.home.join(".claude/plugins/installed_plugins.json"),
        &json!({ "plugins": { "tools@market": [{ "installPath": plugin }] } }).to_string(),
    );
    let names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["tools:review"]);
}

// skips reserved names, and lists a synced skill by its short name unless another command has it
#[test]
fn skips_reserved_names_and_lists_synced_skill_by_short_name_unless_taken() {
    let f = fixture();
    let personal = f.home.join(".claude/skills");
    skill(&personal, "synced", "description: Authored", "Probe skill");
    skill_default(&f.repo.join(".claude/skills"), "Synced");
    skill_default(&personal, "anthropic-skills");
    put(
        &f.home.join(".claude/commands/anthropic-skills/x.md"),
        "Reserved",
    );
    put(
        &f.home.join(".claude/commands/anthropic-skills.md"),
        "Reserved",
    );
    skill_default(&personal.join("synced"), "pdf");
    skill_default(&personal.join("synced"), "deploy");
    skill_default(&personal.join("synced"), "compact");
    skill_default(&personal, "deploy");

    let listed = found(&f.home, &f.cwd);
    let mut names: Vec<String> = listed.iter().map(|c| c.name.clone()).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "anthropic-skills:compact",
            "anthropic-skills:deploy",
            "deploy",
            "pdf"
        ]
    );
    assert_eq!(
        listed
            .iter()
            .find(|c| c.name == "deploy")
            .and_then(|c| c.id.as_deref()),
        Some(real(&personal.join("deploy/SKILL.md")).as_str())
    );
}

// compares synced and local names ignoring case, spacing and compatibility forms
#[test]
fn compares_synced_and_local_names_ignoring_case_spacing_and_compatibility_forms() {
    let f = fixture();
    skill_default(&f.home.join(".claude/skills"), "commit");
    skill_default(&f.home.join(".claude/skills/synced"), "Commit");
    skill_default(&f.home.join(".claude/skills/synced"), "Compact");
    skill_default(&f.home.join(".claude/skills/synced"), "ｄｅｐｌｏｙ");
    skill_default(&f.home.join(".claude/skills"), "deploy");
    skill_default(&f.home.join(".claude/skills/synced"), "fresh");
    let mut names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "anthropic-skills:Commit",
            "anthropic-skills:Compact",
            "anthropic-skills:ｄｅｐｌｏｙ",
            "commit",
            "deploy",
            "fresh",
        ]
    );
}

// treats dash variants as the plain hyphen when a synced name meets a local one
#[test]
fn treats_dash_variants_as_plain_hyphen_when_synced_meets_local() {
    let f = fixture();
    let dashes = [
        "\u{2010}", "\u{2011}", "\u{2013}", "\u{2014}", "\u{2212}", "\u{FE58}", "\u{FF0D}",
    ];
    for (index, dash) in dashes.iter().enumerate() {
        skill_default(
            &f.home.join(".claude/skills"),
            &format!("local{index}-name"),
        );
        skill_default(
            &f.home.join(".claude/skills/synced"),
            &format!("local{index}{dash}name"),
        );
    }
    skill_default(&f.home.join(".claude/skills/synced"), "plain\u{2010}free");
    let names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    for (index, dash) in dashes.iter().enumerate() {
        assert!(names.contains(&format!("anthropic-skills:local{index}{dash}name")));
        assert!(!names.contains(&format!("local{index}{dash}name")));
    }
    assert!(names.contains(&"plain\u{2010}free".to_string()));
}

fn check_invisible(invisible: &str) {
    let f = fixture();
    skill_default(&f.home.join(".claude/skills"), "foo-bar");
    skill_default(
        &f.home.join(".claude/skills/synced"),
        &format!("foo{invisible}-bar"),
    );
    let names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    assert!(names.contains(&format!("anthropic-skills:foo{invisible}-bar")));
    assert!(!names.contains(&format!("foo{invisible}-bar")));
    assert!(names.contains(&"foo-bar".to_string()));
}

#[test]
fn ignores_soft_hyphen_when_synced_meets_local() {
    check_invisible("\u{00AD}");
}
#[test]
fn ignores_combining_grapheme_joiner_when_synced_meets_local() {
    check_invisible("\u{034F}");
}
#[test]
fn ignores_zero_width_space_when_synced_meets_local() {
    check_invisible("\u{200B}");
}
#[test]
fn ignores_word_joiner_when_synced_meets_local() {
    check_invisible("\u{2060}");
}
#[test]
fn ignores_bom_when_synced_meets_local() {
    check_invisible("\u{FEFF}");
}
#[test]
fn ignores_variation_selector_16_when_synced_meets_local() {
    check_invisible("\u{FE0F}");
}

// ignores an invisible character or a space at every position, and composed against decomposed forms
#[test]
fn comparable_name_ignores_invisible_and_space_at_every_position() {
    let invisibles = ["\u{034F}", "\u{200B}", "\u{00AD}", " ", "\u{FEFF}"];
    let bases = [
        "caf\u{00E9}",
        "cafe\u{0301}",
        "foo-bar",
        "Commit",
        "ｄｅｐｌｏｙ",
        "a\u{0301}b",
    ];
    for base in bases {
        let key = comparable_name(base);
        let chars: Vec<char> = base.chars().collect();
        for at in 0..=chars.len() {
            for inv in invisibles {
                let mut inserted = String::new();
                for &c in &chars[..at] {
                    inserted.push(c);
                }
                inserted.push_str(inv);
                for &c in &chars[at..] {
                    inserted.push(c);
                }
                assert_eq!(comparable_name(&inserted), key, "failed for {inserted:?}");
            }
        }
    }
    assert_eq!(
        comparable_name("caf\u{00E9}"),
        comparable_name("cafe\u{0301}")
    );
}

// is a fixed point: comparing a key again gives the same key
#[test]
fn comparable_name_is_a_fixed_point() {
    for base in [
        "caf\u{00E9}",
        "cafe\u{0301}",
        "foo-bar",
        "Commit",
        "ｄｅｐｌｏｙ",
        "a\u{0301}b",
    ] {
        let key = comparable_name(base);
        assert_eq!(comparable_name(&key), key);
    }
}

// converges when lowercasing makes a combining sequence
#[test]
fn comparable_name_converges_when_lowercasing_makes_combining_sequence() {
    let invisibles = ["\u{034F}", "\u{200B}", "\u{00AD}", " ", "\u{FEFF}"];
    for base in ["\u{0130}stanbul", "caf\u{0130}", "\u{0130}\u{0130}"] {
        let key = comparable_name(base);
        assert_eq!(comparable_name(&key), key);
        assert_eq!(comparable_name(&base.replace('\u{0130}', "i\u{0307}")), key);
        let chars: Vec<char> = base.chars().collect();
        for inv in invisibles {
            for at in 0..=chars.len() {
                let mut inserted = String::new();
                for &c in &chars[..at] {
                    inserted.push(c);
                }
                inserted.push_str(inv);
                for &c in &chars[at..] {
                    inserted.push(c);
                }
                assert_eq!(comparable_name(&inserted), key);
                assert_eq!(comparable_name(&comparable_name(&inserted)), key);
            }
        }
    }
}

// converges when compatibility mapping produces a mark that composes only on a second pass
#[test]
fn comparable_name_converges_when_compatibility_mapping_produces_mark() {
    for (spacing, composed) in [
        ("a\u{00A8}", "\u{00E4}"),
        ("e\u{00B4}", "\u{00E9}"),
        ("a\u{02DA}", "\u{00E5}"),
    ] {
        let key = comparable_name(spacing);
        assert_eq!(comparable_name(&key), key);
        assert_eq!(key, comparable_name(composed));
    }
}

// folds case the way Unicode does: final sigma, sharp s and the rest of the case-only pairs
#[test]
fn comparable_name_folds_case_the_way_unicode_does() {
    assert_eq!(comparable_name("ΟΣ"), comparable_name("οσ"));
    assert_eq!(comparable_name("ΟΣΟΣ"), comparable_name("οσος"));
    assert_eq!(comparable_name("Straße"), comparable_name("STRASSE"));

    let mut apart = Vec::new();
    for cp in 0u32..0x30000 {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        let s = c.to_string();
        let upper = s.to_uppercase();
        let lower = s.to_lowercase();
        if upper == lower {
            continue;
        }
        let pairs = [
            (upper.clone(), lower.clone()),
            (format!("a{upper}b"), format!("a{lower}b")),
            (format!("x{upper}"), format!("x{lower}")),
        ];
        if pairs
            .iter()
            .any(|(a, b)| comparable_name(a) != comparable_name(b))
        {
            apart.push(format!("{cp:x}"));
        }
    }
    assert_eq!(apart, vec!["131"]);
}

// keeps the dotless i apart from i, but not capital I from i
#[test]
fn comparable_name_keeps_dotless_i_apart_from_i() {
    assert_ne!(comparable_name("\u{0131}"), comparable_name("i"));
    assert_ne!(comparable_name("\u{0131}"), comparable_name("I"));
    assert_eq!(comparable_name("I"), comparable_name("i"));
}

// lists a synced skill under its namespace when only the case of a Greek name differs
#[test]
fn lists_a_synced_skill_under_namespace_when_greek_case_differs() {
    let f = fixture();
    skill_default(&f.home.join(".claude/skills"), "οσ");
    skill_default(&f.home.join(".claude/skills/synced"), "ΟΣ");
    let names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    assert!(names.contains(&"anthropic-skills:ΟΣ".to_string()));
    assert!(!names.contains(&"ΟΣ".to_string()));
}

// keeps names that differ apart
#[test]
fn comparable_name_keeps_names_that_differ_apart() {
    assert_ne!(comparable_name("café"), comparable_name("cafe"));
    assert_ne!(comparable_name("foo-bar"), comparable_name("foobar"));
}

// keeps plugin-authoring, a built-in plugin's skill, whatever skillOverrides says
#[test]
fn keeps_plugin_authoring_whatever_skill_overrides_says() {
    let f = fixture();
    put(
        &f.home.join(".claude/settings.json"),
        &json!({ "skillOverrides": { "plugin-authoring": "off", "verify": "off" } }).to_string(),
    );
    let rows = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    );
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "plugin-authoring")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
    assert!(rows.iter().all(|r| r.name != "verify"));
}

// names Claude's own commands apart from its bundled skills
#[test]
fn names_claudes_own_commands_apart_from_bundled_skills() {
    let names = claude_command_names();
    for expected in ["compact", "plugin-authoring", "config", "heapdump"] {
        assert!(names.contains(&expected.to_string()));
    }
    for skill in ["doctor", "code-review", "simplify"] {
        assert!(!names.contains(&skill.to_string()));
    }
    assert_eq!(names.iter().collect::<HashSet<_>>().len(), names.len());
}

// gives every discovered row a stable id
#[test]
fn gives_every_discovered_row_a_stable_id() {
    let f = fixture();
    skill_default(&f.repo.join(".claude/skills"), "one");
    put(&f.repo.join(".claude/commands/two.md"), "Two");
    let mut ids: Vec<String> = found(&f.home, &f.cwd)
        .into_iter()
        .filter_map(|c| c.id)
        .collect();
    ids.sort();
    let mut expected = vec![
        real(&f.repo.join(".claude/commands/two.md")),
        real(&f.repo.join(".claude/skills/one/SKILL.md")),
    ];
    expected.sort();
    assert_eq!(ids, expected);
}

// hides a bundled skill whose skillOverrides entry is off, and leaves static builtins alone
#[test]
fn hides_bundled_skill_whose_override_is_off_and_leaves_static_builtins_alone() {
    let f = fixture();
    let rows = || {
        pane_commands(
            Some("claude"),
            Some(&f.cwd.to_string_lossy()),
            &f.home.to_string_lossy(),
            ProcessRoots::default(),
            None,
            Some(HashMap::new()),
        )
    };
    assert_eq!(
        rows()
            .iter()
            .find(|r| r.name == "code-review")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
    put(
        &f.home.join(".claude/settings.json"),
        &json!({ "skillOverrides": { "code-review": "off", "doctor": "off", "compact": "off", "loop": "name-only" } }).to_string(),
    );
    let r2 = rows();
    for name in ["code-review", "doctor"] {
        assert!(r2.iter().all(|r| r.name != name));
    }
    assert_eq!(
        r2.iter()
            .find(|r| r.name == "review")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
    assert_eq!(
        r2.iter()
            .find(|r| r.name == "compact")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
    assert_eq!(
        r2.iter()
            .find(|r| r.name == "loop")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
    fs::remove_file(f.home.join(".claude/settings.json")).expect("rm");
    assert_eq!(
        rows()
            .iter()
            .find(|r| r.name == "code-review")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
}

// lets a skill replace a bundled one of the same name, marked as shadowing it
#[test]
fn lets_a_skill_replace_a_bundled_one_marked_as_shadowing() {
    let f = fixture();
    skill_default(&f.cwd.join(".claude/skills"), "doctor");
    let rows: Vec<SlashCommand> = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|r| r.name == "doctor")
    .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, CommandSource::Skill);
    assert_eq!(rows[0].shadows, Some(CommandShadows::Builtin));
}

// honors user-invocable off in a legacy command file
#[test]
fn honors_user_invocable_off_in_legacy_command_file() {
    let f = fixture();
    put(
        &f.repo.join(".claude/commands/hidden.md"),
        "---\nuser-invocable: false\n---\nHidden",
    );
    put(
        &f.repo.join(".claude/commands/team/inner.md"),
        "---\nuser-invocable: no\n---\nHidden",
    );
    put(
        &f.home.join(".claude/commands/personal.md"),
        "---\nuser-invocable: false\n---\nHidden",
    );
    put(
        &f.repo.join(".claude/commands/shown.md"),
        "---\nuser-invocable: true\n---\nShown",
    );
    let names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["shown"]);
}

// skips a skill in a reserved folder whatever its frontmatter name says
#[test]
fn skips_a_skill_in_a_reserved_folder_whatever_its_frontmatter_says() {
    let f = fixture();
    skill(
        &f.repo.join(".claude/skills"),
        "anthropic-skills",
        "name: sneaky",
        "Probe skill",
    );
    skill(
        &f.repo.join(".claude/skills"),
        "Anthropic-Skills:x",
        "name: sneaky2",
        "Probe skill",
    );
    skill(
        &f.home.join(".claude/skills"),
        "anthropic-skills",
        "name: sneaky3",
        "Probe skill",
    );
    skill(
        &f.repo.join(".claude/skills"),
        "fine",
        "name: anthropic-skills:renamed",
        "Probe skill",
    );
    skill_default(&f.repo.join(".claude/skills"), "ok");
    let names: Vec<String> = found(&f.home, &f.cwd).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["ok"]);
}

// lists the screens with visibility terminal and the hidden four as agent-hidden
#[test]
fn lists_the_screens_with_visibility_terminal_and_hidden_four_as_agent_hidden() {
    let f = fixture();
    let rows = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    );
    for name in [
        "config", "usage", "cost", "status", "help", "add-dir", "mcp",
    ] {
        assert_eq!(
            rows.iter()
                .find(|r| r.name == name)
                .and_then(|r| r.visibility),
            Some(CommandVisibility::Terminal)
        );
    }
    for name in ["fast", "export", "context", "plan"] {
        assert_eq!(
            rows.iter()
                .find(|r| r.name == name)
                .and_then(|r| r.visibility),
            Some(CommandVisibility::Offered)
        );
    }
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "heapdump")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::AgentHidden)
    );
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "compact")
            .and_then(|r| r.visibility),
        Some(CommandVisibility::Offered)
    );
}

// shows one compact row, marked as shadowing the builtin, when a skill has that name
#[test]
fn shows_one_compact_row_marked_as_shadowing_when_skill_has_that_name() {
    let f = fixture();
    skill_default(&f.cwd.join(".claude/skills"), "compact");
    let rows: Vec<SlashCommand> = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|r| r.name == "compact")
    .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].shadows, Some(CommandShadows::Builtin));
    assert_eq!(rows[0].source, CommandSource::Skill);
}

// lists a skill reached through a symlinked alias root once, identified by its real file
#[test]
fn lists_a_skill_reached_through_symlinked_alias_root_once() {
    let f = fixture();
    skill(
        &f.home.join(".claude/skills"),
        "aliased",
        "description: Aliased",
        "Probe skill",
    );
    fs::create_dir_all(f.repo.join(".claude")).expect("mkdir");
    symlink(f.home.join(".claude/skills"), f.repo.join(".claude/skills")).expect("symlink");
    let rows: Vec<SlashCommand> = pane_commands(
        Some("claude"),
        Some(&f.cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|r| r.name == "aliased")
    .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, CommandSource::Skill);
    assert_eq!(rows[0].origin, Some(CommandOrigin::User));
    assert_eq!(
        rows[0].id.as_deref(),
        Some(real(&f.home.join(".claude/skills/aliased/SKILL.md")).as_str())
    );
}
