use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use ovis_skills_scanner::codex::{admin_skills_root, source};
use ovis_skills_scanner::{
    AgentCommandContext, CommandForm, CommandInteraction, CommandOrigin, CommandSource,
    CommandTrigger, CommandVisibility, PinVersion, ProcessRoots, SlashCommand, pane_commands,
};
use serde_json::json;
use tempfile::TempDir;

const PINNED_SLASH_TABLE: &[&str] = &[
    "model",
    "daybreak",
    "ide",
    "permissions",
    "keymap",
    "vim",
    "setup-default-sandbox",
    "experimental",
    "approve",
    "memories",
    "skills",
    "import",
    "hooks",
    "review",
    "rename",
    "new",
    "archive",
    "delete",
    "resume",
    "fork",
    "worktree",
    "init",
    "compact",
    "config",
    "recap",
    "plan",
    "voice",
    "goal",
    "agents",
    "side",
    "btw",
    "copy",
    "export",
    "raw",
    "tui",
    "diff",
    "mention",
    "status",
    "daemon",
    "warnings",
    "cd",
    "pwd",
    "usage",
    "title",
    "statusline",
    "theme",
    "pets",
    "mcp",
    "apps",
    "plugins",
    "logout",
    "quit",
    "exit",
    "feedback",
    "ps",
    "stop",
    "clear",
    "subagents",
    "debug-config",
    "debug-m-drop",
    "debug-m-update",
];

const POPUP_HIDDEN: &[&str] = &["apps", "debug-config", "debug-m-drop", "debug-m-update"];

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    store: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    Fixture {
        home: root.join("home"),
        repo: root.join("repo"),
        store: root.join("profile"),
        root,
        _dir: dir,
    }
}

fn put(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, text).expect("write");
}

fn skill(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name).join("SKILL.md");
    put(
        &path,
        &format!("---\nname: {name}\ndescription: First sentence. Second sentence.\n---\nBody\n"),
    );
    path
}

fn discover(
    home: &Path,
    cwd: Option<&Path>,
    environ: Option<Vec<String>>,
    version: Option<&str>,
) -> Vec<SlashCommand> {
    source().discover(&AgentCommandContext {
        home: home.to_string_lossy().into_owned(),
        cwd: cwd.map(|p| p.to_string_lossy().into_owned()),
        repo_root: None,
        env: environ,
        roots: ProcessRoots::default(),
        version: version.map(str::to_string),
        server_env: Some(HashMap::new()),
    })
}

fn real(path: &Path) -> String {
    fs::canonicalize(path)
        .expect("canonicalize")
        .to_string_lossy()
        .into_owned()
}

// loads ancestor, shared, legacy, system, nested, nameless and linked skills with their origins
#[test]
fn loads_ancestor_shared_legacy_system_nested_nameless_and_linked_skills() {
    let f = fixture();
    let cwd = f.repo.join("packages/app");
    fs::create_dir_all(&cwd).expect("mkdir");
    put(&f.repo.join(".git"), "");
    skill(&f.root.join(".agents/skills"), "outside");
    for directory in [&f.repo, &f.repo.join("packages"), &cwd] {
        skill(&directory.join(".agents/skills"), "same");
    }
    skill(&f.home.join(".agents/skills"), "shared");
    skill(&f.home.join(".codex/skills"), "legacy");
    skill(&f.home.join(".codex/skills/.system"), "creator");
    skill(&cwd.join(".codex/skills"), "unsupported");
    let linked = skill(&f.root.join("links"), "target");
    symlink(linked.parent().unwrap(), f.home.join(".agents/skills/link")).expect("symlink");
    skill(&f.home.join(".agents/skills/group"), "nested");
    put(
        &f.home.join(".agents/skills/missing-description/SKILL.md"),
        "---\nname: missing-description\n---\nBody",
    );
    put(
        &f.home.join(".agents/skills/missing-name/SKILL.md"),
        "---\ndescription: Named by its directory\n---\n",
    );
    put(&f.home.join(".agents/skills/.ignore"), "shared/\n");

    let commands: Vec<SlashCommand> = pane_commands(
        Some("codex"),
        Some(&cwd.to_string_lossy()),
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source == CommandSource::Skill)
    .collect();

    let summary: Vec<(&str, Option<CommandOrigin>, Option<CommandTrigger>)> = commands
        .iter()
        .map(|c| (c.name.as_str(), c.origin, c.trigger))
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "creator",
                Some(CommandOrigin::Bundled),
                Some(CommandTrigger::Dollar)
            ),
            (
                "legacy",
                Some(CommandOrigin::User),
                Some(CommandTrigger::Dollar)
            ),
            (
                "missing-name",
                Some(CommandOrigin::User),
                Some(CommandTrigger::Dollar)
            ),
            (
                "nested",
                Some(CommandOrigin::User),
                Some(CommandTrigger::Dollar)
            ),
            (
                "same",
                Some(CommandOrigin::Project),
                Some(CommandTrigger::Dollar)
            ),
            (
                "same",
                Some(CommandOrigin::Project),
                Some(CommandTrigger::Dollar)
            ),
            (
                "same",
                Some(CommandOrigin::Project),
                Some(CommandTrigger::Dollar)
            ),
            (
                "shared",
                Some(CommandOrigin::User),
                Some(CommandTrigger::Dollar)
            ),
            (
                "target",
                Some(CommandOrigin::User),
                Some(CommandTrigger::Dollar)
            ),
            (
                "unsupported",
                Some(CommandOrigin::Project),
                Some(CommandTrigger::Dollar)
            ),
        ]
    );
    assert!(
        commands
            .iter()
            .filter(|c| c.name != "missing-name")
            .all(|c| c.description == "First sentence. Second sentence.")
    );
}

// uses the pane CODEX_HOME and, before 0.118.0, only direct Markdown prompts
#[test]
fn uses_pane_codex_home_and_before_0_118_only_direct_markdown_prompts() {
    let f = fixture();
    skill(&f.home.join(".codex/skills"), "wrong-store");
    skill(&f.store.join("skills"), "profile");
    put(
        &f.store.join("prompts/review.md"),
        "---\ndescription: Review staged files\n---\nReview",
    );
    put(&f.store.join("prompts/nested/hidden.md"), "Hidden");
    put(&f.store.join("prompts/ignored.txt"), "Ignored");

    let commands = discover(
        &f.home,
        None,
        Some(vec![format!("CODEX_HOME={}", f.store.display())]),
        Some("0.117.0"),
    );
    let summary: Vec<(&str, CommandSource, Option<CommandTrigger>)> = commands
        .iter()
        .map(|c| (c.name.as_str(), c.source, c.trigger))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("prompts:review", CommandSource::User, None),
            (
                "profile",
                CommandSource::Skill,
                Some(CommandTrigger::Dollar)
            ),
        ]
    );
}

// excludes disabled canonical paths including symlink aliases
#[test]
fn excludes_disabled_canonical_paths_including_symlink_aliases() {
    let f = fixture();
    let disabled = skill(&f.store.join("skills"), "disabled");
    skill(&f.store.join("skills"), "enabled");
    fs::create_dir_all(f.home.join(".agents/skills")).expect("mkdir");
    symlink(
        disabled.parent().unwrap(),
        f.home.join(".agents/skills/alias"),
    )
    .expect("symlink");
    put(
        &f.store.join("config.toml"),
        &format!(
            "[[skills.config]]\npath = {}\nenabled = false\n",
            serde_json::to_string(&disabled.to_string_lossy()).unwrap()
        ),
    );
    let names: Vec<String> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots {
            environ: Some(vec![format!("CODEX_HOME={}", f.store.display())]),
            ..Default::default()
        },
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source == CommandSource::Skill)
    .map(|c| c.name)
    .collect();
    assert_eq!(names, vec!["enabled"]);
}

// keeps skills discoverable when TOML is malformed
#[test]
fn keeps_skills_discoverable_when_toml_is_malformed() {
    let f = fixture();
    skill(&f.home.join(".codex/skills"), "available");
    put(
        &f.home.join(".codex/config.toml"),
        "[[skills.config]\nenabled = false",
    );
    let rows = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    );
    assert!(rows.iter().any(|c| c.name == "available"));
}

// loads enabled marketplace plugins and omits disabled or unconfigured ones
#[test]
fn loads_enabled_marketplace_plugins_and_omits_disabled_or_unconfigured() {
    let f = fixture();
    let store = f.home.join(".codex");
    skill(
        &store.join("plugins/cache/market/enabled/1.0/skills"),
        "plugin-skill",
    );
    skill(
        &store.join("plugins/cache/market/disabled/1.0/skills"),
        "disabled-skill",
    );
    skill(
        &store.join("plugins/cache/other-market/enabled/1.0/skills"),
        "other-market-skill",
    );
    skill(
        &store.join("plugins/cache/unconfigured/1.0/skills"),
        "unconfigured-skill",
    );
    put(
        &store.join("config.toml"),
        "[plugins.\"enabled@market\"]\nenabled = true\n[plugins.\"disabled@market\"]\nenabled = false\n",
    );
    let rows: Vec<SlashCommand> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.origin == Some(CommandOrigin::Plugin))
    .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "enabled:plugin-skill");
    assert_eq!(rows[0].description, "First sentence. Second sentence.");
    assert_eq!(rows[0].source, CommandSource::Skill);
    assert_eq!(rows[0].trigger, Some(CommandTrigger::Dollar));
    assert_eq!(
        rows[0].id.as_deref(),
        Some(
            real(&store.join("plugins/cache/market/enabled/1.0/skills/plugin-skill/SKILL.md"))
                .as_str()
        )
    );
}

// includes every cached plugin without a plugin table and bounds cache cycles
#[test]
fn includes_every_cached_plugin_without_plugin_table_and_bounds_cache_cycles() {
    let f = fixture();
    let cache = f.home.join(".codex/plugins/cache");
    skill(&cache.join("simple-plugin/v1/skills"), "simple");
    skill(&cache.join("market/plugin/v1/skills"), "marketplace");
    symlink(&cache, cache.join("cycle")).expect("symlink");
    let names: Vec<String> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.origin == Some(CommandOrigin::Plugin))
    .map(|c| c.name)
    .collect();
    assert_eq!(names, vec!["plugin:marketplace", "simple-plugin:simple"]);
}

// skips a stale plugin link without hiding the plugins beside it
#[test]
fn skips_stale_plugin_link_without_hiding_plugins_beside_it() {
    let f = fixture();
    let market = f.home.join(".codex/plugins/cache/market");
    for index in [1, 2, 3] {
        skill(
            &market.join(format!("plugin-{index}/1.0/skills")),
            &format!("kept-{index}"),
        );
        if index < 3 {
            symlink(market.join("gone"), market.join(format!("stale-{index}"))).expect("symlink");
        }
    }
    let names: Vec<String> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.origin == Some(CommandOrigin::Plugin))
    .map(|c| c.name)
    .collect();
    assert_eq!(
        names,
        vec!["plugin-1:kept-1", "plugin-2:kept-2", "plugin-3:kept-3"]
    );
}

// loads a plugin version and its latest link once
#[test]
fn loads_a_plugin_version_and_its_latest_link_once() {
    let f = fixture();
    let plugin = f.home.join(".codex/plugins/cache/market/chrome");
    skill(&plugin.join("1.0/skills"), "control-chrome");
    symlink(plugin.join("1.0"), plugin.join("latest")).expect("symlink");
    let names: Vec<String> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.origin == Some(CommandOrigin::Plugin))
    .map(|c| c.name)
    .collect();
    assert_eq!(names, vec!["chrome:control-chrome"]);
}

// carries the pin its builtin table and forms were checked against
#[test]
fn carries_the_pin_its_builtin_table_and_forms_were_checked_against() {
    let s = source();
    assert_eq!(s.pin, Some(PinVersion::Single("0.163.0")));
    for name in s.forms.keys() {
        assert!(s.builtins.contains(name));
    }
    assert!(s.builtins.contains(&"model".to_string()));
    assert!(s.builtins.contains(&"subagents".to_string()));
}

// lists exactly the builtins of the pinned slash table
#[test]
fn lists_exactly_the_builtins_of_the_pinned_slash_table() {
    let s = source();
    let mut got = s.builtins.clone();
    got.sort();
    let mut expected: Vec<String> = PINNED_SLASH_TABLE.iter().map(|&x| x.to_string()).collect();
    expected.sort();
    assert_eq!(got, expected);
    assert_eq!(
        s.builtins.iter().collect::<HashSet<_>>().len(),
        s.builtins.len()
    );
    assert!(!s.builtins.contains(&"fast".to_string()));
    for name in s.descriptions.keys() {
        assert!(s.builtins.contains(name));
    }
    for name in &s.builtins {
        assert!(s.descriptions.get(name).is_some_and(|d| !d.is_empty()));
    }
}

// offers the nine former exclusions and the other TUI-only screens as terminal-bound builtins
#[test]
fn offers_former_exclusions_and_tui_only_screens_as_terminal_bound() {
    let s = source();
    let mut expected: Vec<&str> = vec![
        "resume",
        "permissions",
        "agents",
        "hooks",
        "mcp",
        "plugins",
        "skills",
        "voice",
        "theme",
        "config",
        "setup-default-sandbox",
        "keymap",
        "experimental",
        "approve",
        "memories",
        "import",
        "new",
        "archive",
        "delete",
        "fork",
        "worktree",
        "side",
        "btw",
        "copy",
        "tui",
        "mention",
        "daemon",
        "warnings",
        "cd",
        "usage",
        "title",
        "statusline",
        "pets",
        "feedback",
        "subagents",
        "vim",
        "logout",
    ];
    expected.sort();
    let mut got = s.terminal_bound.clone();
    got.sort();
    assert_eq!(got, expected);
    for name in &s.terminal_bound {
        assert!(s.builtins.contains(name));
    }
    assert!(!s.builtins.contains(&"help".to_string()));
}

// types the forms codex-rs/tui/src/slash_command.rs at rust-v0.163.0 gives each command
#[test]
fn types_the_forms_for_each_command() {
    let s = source();
    assert_eq!(
        s.forms.get("model").unwrap(),
        &vec![CommandForm::bare_dialog("codex-model")]
    );
    for name in ["status", "diff", "pwd", "ps", "mcp"] {
        assert_eq!(
            s.forms.get(name).unwrap(),
            &vec![CommandForm::bare(CommandInteraction::Terminal)]
        );
    }
    for name in ["init", "compact"] {
        assert_eq!(
            s.forms.get(name).unwrap(),
            &vec![CommandForm::bare(CommandInteraction::None)]
        );
    }
    for name in ["rename", "export"] {
        assert_eq!(
            s.forms.get(name).unwrap(),
            &vec![
                CommandForm::bare(CommandInteraction::Terminal),
                CommandForm::other(CommandInteraction::None),
            ]
        );
    }
    assert_eq!(
        s.forms.get("goal").unwrap(),
        &vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::sub("edit", CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ]
    );
}

// keeps a bare /review in the terminal and sends /review <text>
#[test]
fn keeps_bare_review_in_terminal_and_sends_review_text() {
    let review = vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::None),
    ];
    assert_eq!(source().forms.get("review"), Some(&review));
    let f = fixture();
    let rows = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    );
    assert_eq!(
        rows.iter()
            .find(|c| c.name == "review")
            .and_then(|c| c.forms.as_ref()),
        Some(&review)
    );
}

// marks what the pinned popup hides as agent-hidden, and nothing else
#[test]
fn marks_popup_hidden_as_agent_hidden_and_nothing_else() {
    let s = source();
    let mut got = s.agent_hidden.clone();
    got.sort();
    let mut expected: Vec<String> = POPUP_HIDDEN.iter().map(|&x| x.to_string()).collect();
    expected.sort();
    assert_eq!(got, expected);
    for &name in POPUP_HIDDEN {
        assert!(s.builtins.contains(&name.to_string()));
        assert!(!s.terminal_bound.contains(&name.to_string()));
    }
    let f = fixture();
    let rows: Vec<SlashCommand> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source == CommandSource::Builtin)
    .collect();
    for row in &rows {
        let exp = if POPUP_HIDDEN.contains(&row.name.as_str()) {
            CommandVisibility::AgentHidden
        } else if s.terminal_bound.contains(&row.name) {
            CommandVisibility::Terminal
        } else {
            CommandVisibility::Offered
        };
        assert_eq!(row.visibility, Some(exp));
    }
    assert_eq!(
        rows.iter()
            .find(|c| c.name == "apps")
            .and_then(|c| c.visibility),
        Some(CommandVisibility::AgentHidden)
    );
}

// lists every former exclusion with visibility terminal in the pane catalog
#[test]
fn lists_every_former_exclusion_with_visibility_terminal() {
    let f = fixture();
    let rows: Vec<SlashCommand> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.source == CommandSource::Builtin)
    .collect();
    for name in [
        "resume",
        "permissions",
        "agents",
        "hooks",
        "mcp",
        "plugins",
        "skills",
        "voice",
        "theme",
    ] {
        assert_eq!(
            rows.iter()
                .find(|c| c.name == name)
                .and_then(|c| c.visibility),
            Some(CommandVisibility::Terminal)
        );
    }
    assert_eq!(
        rows.iter()
            .find(|c| c.name == "model")
            .and_then(|c| c.visibility),
        Some(CommandVisibility::Offered)
    );
}

fn prompt_home() -> Fixture {
    let f = fixture();
    put(
        &f.home.join(".codex/prompts/foo.md"),
        "---\ndescription: Custom prompt\n---\nBody",
    );
    f
}

fn prompts_for(home: &Path, version: Option<&str>) -> Vec<String> {
    discover(home, None, None, version)
        .into_iter()
        .filter(|c| c.name.starts_with("prompts:"))
        .map(|c| c.name)
        .collect()
}

// offers no prompts:<name> from 0.118.0 on, nor when the version is unknown
#[test]
fn offers_no_prompts_from_0_118_on_nor_when_version_unknown() {
    let f = prompt_home();
    assert!(prompts_for(&f.home, Some("0.162.1")).is_empty());
    assert!(prompts_for(&f.home, Some("0.118.0")).is_empty());
    assert!(prompts_for(&f.home, None).is_empty());
}

// offers no prompts:<name> in the pane catalog for a version-less or current Codex
#[test]
fn offers_no_prompts_in_pane_catalog_for_current_codex() {
    let f = prompt_home();
    for version in [None, Some("0.162.1")] {
        let rows = pane_commands(
            Some("codex"),
            None,
            &f.home.to_string_lossy(),
            ProcessRoots::default(),
            version,
            Some(HashMap::new()),
        );
        assert!(!rows.iter().any(|c| c.name.starts_with("prompts:")));
    }
    let rows = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        Some("0.117.0"),
        Some(HashMap::new()),
    );
    assert!(rows.iter().any(|c| c.name == "prompts:foo"));
}

// still offers prompts:<name> for a version before 0.118.0
#[test]
fn still_offers_prompts_for_version_before_0_118() {
    let f1 = prompt_home();
    assert_eq!(prompts_for(&f1.home, Some("0.117.0")), vec!["prompts:foo"]);
    let f2 = prompt_home();
    assert_eq!(prompts_for(&f2.home, Some("0.9.4")), vec!["prompts:foo"]);
}

// walks skill roots to depth 6 through directory links and never through a SKILL.md link
#[test]
fn walks_skill_roots_to_depth_6_through_dir_links_never_skill_md_link() {
    let f = fixture();
    let base = f.home.join(".agents/skills");
    skill(&base.join("a"), "depth-two");
    skill(&base.join("a/b/c/d/e"), "depth-six");
    skill(&base.join("a/b/c/d/e/x"), "depth-seven");
    skill(&base.join(".hidden"), "hidden");
    let outside = skill(&f.root.join("outside"), "linked-dir");
    symlink(outside.parent().unwrap(), base.join("a/link")).expect("symlink");
    let real_skill = skill(&f.root.join("elsewhere"), "file-link");
    put(&base.join("file-link/placeholder"), "");
    symlink(&real_skill, base.join("file-link/SKILL.md")).expect("symlink");

    let names: Vec<String> = discover(&f.home, None, None, None)
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert!(names.contains(&"depth-two".to_string()));
    assert!(names.contains(&"depth-six".to_string()));
    assert!(names.contains(&"linked-dir".to_string()));
    assert!(!names.contains(&"depth-seven".to_string()));
    assert!(!names.contains(&"hidden".to_string()));
    assert!(!names.contains(&"file-link".to_string()));
}

// names a skill after its directory when the name is missing or blank
#[test]
fn names_a_skill_after_its_directory_when_missing_or_blank() {
    let f = fixture();
    put(
        &f.home.join(".agents/skills/from-dir/SKILL.md"),
        "---\ndescription: No name\n---\n",
    );
    put(
        &f.home.join(".agents/skills/blank/SKILL.md"),
        "---\nname: \"  \"\ndescription: Blank name\n---\n",
    );
    let mut names: Vec<String> = discover(&f.home, None, None, None)
        .into_iter()
        .map(|c| c.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["blank", "from-dir"]);
}

// keeps same-name skills from different roots with distinct ids and loads a file reached twice once
#[test]
fn keeps_same_name_skills_from_different_roots_with_distinct_ids() {
    let f = fixture();
    let first = skill(&f.home.join(".agents/skills"), "same");
    let second = skill(&f.home.join(".codex/skills"), "same");
    symlink(first.parent().unwrap(), f.home.join(".codex/skills/alias")).expect("symlink");

    let mut ids: Vec<String> = discover(&f.home, None, None, None)
        .into_iter()
        .filter(|c| c.name == "same")
        .filter_map(|c| c.id)
        .collect();
    ids.sort();
    let mut expected = vec![real(&first), real(&second)];
    expected.sort();
    assert_eq!(ids, expected);

    let mut cat_ids: Vec<String> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.name == "same")
    .filter_map(|c| c.id)
    .collect();
    cat_ids.sort();
    assert_eq!(cat_ids, expected);
}

// qualifies a plugin skill with the name in its plugin manifest, else its cache directory
#[test]
fn qualifies_plugin_skill_with_manifest_name_else_cache_dir() {
    let f = fixture();
    let cache = f.home.join(".codex/plugins/cache");
    skill(&cache.join("market/dir-named/1.0/skills"), "alpha");
    skill(&cache.join("market/manifest-dir/1.0/skills"), "beta");
    put(
        &cache.join("market/manifest-dir/1.0/.codex-plugin/plugin.json"),
        &json!({ "name": "declared" }).to_string(),
    );
    let mut names: Vec<String> = discover(&f.home, None, None, None)
        .into_iter()
        .filter(|c| c.origin == Some(CommandOrigin::Plugin))
        .map(|c| c.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["declared:beta", "dir-named:alpha"]);
}

// qualifies a plugin skill under any root with the name of the manifest above it
#[test]
fn qualifies_plugin_skill_under_any_root_with_manifest_above_it() {
    let f = fixture();
    let cwd = f.repo.join("app");
    fs::create_dir_all(&cwd).expect("mkdir");
    put(&f.repo.join(".git"), "");
    let base = cwd.join(".agents/skills");
    skill(&base.join("nested-plugin/skills"), "search");
    put(
        &base.join("nested-plugin/.codex-plugin/plugin.json"),
        &json!({ "name": "nested" }).to_string(),
    );
    skill(&base, "plain");
    let mut names: Vec<String> = discover(&f.home, Some(&cwd), None, None)
        .into_iter()
        .filter(|c| c.origin == Some(CommandOrigin::Project))
        .map(|c| c.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["nested:search", "plain"]);
}

// loads project .codex/skills from the repository's directories
#[test]
fn loads_project_codex_skills_from_repository_directories() {
    let f = fixture();
    let cwd = f.repo.join("app");
    fs::create_dir_all(&cwd).expect("mkdir");
    put(&f.repo.join(".git"), "");
    skill(&f.repo.join(".codex/skills"), "repo-level");
    skill(&cwd.join(".codex/skills"), "app-level");
    let mut names: Vec<String> = discover(&f.home, Some(&cwd), None, None)
        .into_iter()
        .filter(|c| c.origin == Some(CommandOrigin::Project))
        .map(|c| c.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["app-level", "repo-level"]);
}

// reads the Windows admin root from ProgramData and /etc/codex/skills elsewhere
#[test]
fn reads_windows_admin_root_from_program_data_and_etc_elsewhere() {
    assert_eq!(
        admin_skills_root(
            "win32",
            Some(&["ProgramData=C:\\ProgramData".to_string()]),
            None
        ),
        Some("C:\\ProgramData\\OpenAI\\Codex\\skills".to_string())
    );
    assert_eq!(
        admin_skills_root("win32", None, Some("D:\\PD")),
        Some("D:\\PD\\OpenAI\\Codex\\skills".to_string())
    );
    assert_eq!(admin_skills_root("win32", None, None), None);
    assert_eq!(
        admin_skills_root("linux", None, None),
        Some("/etc/codex/skills".to_string())
    );
}

// lists a skill reached through a symlinked alias root once, identified by its real file
#[test]
fn lists_skill_reached_through_symlinked_alias_root_once() {
    let f = fixture();
    put(
        &f.home.join(".codex/skills/aliased/SKILL.md"),
        "---\nname: aliased\ndescription: Aliased skill\n---\n",
    );
    fs::create_dir_all(f.home.join(".agents")).expect("mkdir");
    symlink(f.home.join(".codex/skills"), f.home.join(".agents/skills")).expect("symlink");
    let rows: Vec<SlashCommand> = pane_commands(
        Some("codex"),
        None,
        &f.home.to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    )
    .into_iter()
    .filter(|c| c.name == "aliased")
    .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, CommandSource::Skill);
    assert_eq!(rows[0].trigger, Some(CommandTrigger::Dollar));
    assert_eq!(
        rows[0].id.as_deref(),
        Some(real(&f.home.join(".codex/skills/aliased/SKILL.md")).as_str())
    );
}

// resolves at most a walk's folder budget in a folder whose skill links fan out
#[test]
fn resolves_at_most_a_walks_folder_budget_in_fanout_folder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let folder = root.join("proj");
    fs::create_dir_all(folder.join(".git")).expect("mkdir");
    let base = folder.join(".agents/skills");
    let levels: Vec<PathBuf> = (0..12).map(|d| base.join(format!("level{d}"))).collect();
    for level in &levels {
        fs::create_dir_all(level).expect("mkdir");
    }
    for depth in 0..11 {
        for link in 0..5 {
            symlink(
                &levels[depth + 1],
                levels[depth].join(format!("link{link}")),
            )
            .expect("symlink");
        }
    }
    // Must complete swiftly within MAX_WALK_FOLDERS budget rather than exploring 5^11 paths
    let rows = pane_commands(
        Some("codex"),
        Some(&folder.to_string_lossy()),
        &root.join("home").to_string_lossy(),
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    );
    assert!(!rows.is_empty());
}
