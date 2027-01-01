use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use ovis_skills_scanner::walk::{
    CustomCommandSteps, LooseMarkdown, WalkBudget, WalkDepth, WalkRules, WalkSkillSteps,
    ancestors_to_repo_root, create_walk_budget, custom_commands, parse_jsonc, read_frontmatter,
    read_json_sync, user_home, walk_skills,
};
use ovis_skills_scanner::{
    AgentCommandContext, CommandOrigin, CommandSource, ProcessRoots, pane_commands,
};
use serde_json::json;
use tempfile::TempDir;

fn temp() -> TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn put(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, content).expect("write");
}

fn recursive_rules() -> WalkRules<'static> {
    WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: LooseMarkdown::Root,
        ignore_files: true,
        require_description: true,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    }
}

fn one_rules() -> WalkRules<'static> {
    WalkRules {
        depth: WalkDepth::One,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: false,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    }
}

fn lattice(root: &Path) {
    for level in 0..8 {
        let directory = root.join(level.to_string());
        for entry in 0..20 {
            put(&directory.join(format!("file-{entry}.md")), "Body\n");
        }
        if level < 7 {
            for link in 0..3 {
                symlink(
                    root.join((level + 1).to_string()),
                    directory.join(format!("link-{link}")),
                )
                .expect("symlink");
            }
        }
    }
}

fn check_resumed_exhausted(kind: &str, exhausted: &str) {
    let dir = temp();
    let root = dir.path();
    put(&root.join("file.md"), "Body");
    let mut budget = WalkBudget {
        folders: 16,
        entries: 16,
        reads: 16,
    };
    if kind == "commands" {
        let mut walk = CustomCommandSteps::new(root, CommandSource::Skill, None, false);
        assert!(walk.next_step(&mut budget).is_some());
        match exhausted {
            "folders" => budget.folders = 0,
            "entries" => budget.entries = 0,
            "reads" => budget.reads = 0,
            _ => unreachable!(),
        }
        let before = budget.clone();
        assert!(walk.next_step(&mut budget).is_none());
        assert_eq!(budget, before);
    } else {
        let rules = WalkRules {
            depth: if kind == "one-level" {
                WalkDepth::One
            } else {
                WalkDepth::Recursive
            },
            ignore_files: false,
            ..recursive_rules()
        };
        let mut walk = WalkSkillSteps::new(root, &rules);
        assert!(walk.next_step(&mut budget).is_some());
        match exhausted {
            "folders" => budget.folders = 0,
            "entries" => budget.entries = 0,
            "reads" => budget.reads = 0,
            _ => unreachable!(),
        }
        let before = budget.clone();
        assert!(walk.next_step(&mut budget).is_none());
        assert_eq!(budget, before);
    }
}

// does no resumed directory work in skills/commands/one-level after folders/entries/reads is exhausted
#[test]
fn does_no_resumed_directory_work_in_skills_after_folders_exhausted() {
    check_resumed_exhausted("skills", "folders");
}
#[test]
fn does_no_resumed_directory_work_in_skills_after_entries_exhausted() {
    check_resumed_exhausted("skills", "entries");
}
#[test]
fn does_no_resumed_directory_work_in_skills_after_reads_exhausted() {
    check_resumed_exhausted("skills", "reads");
}
#[test]
fn does_no_resumed_directory_work_in_commands_after_folders_exhausted() {
    check_resumed_exhausted("commands", "folders");
}
#[test]
fn does_no_resumed_directory_work_in_commands_after_entries_exhausted() {
    check_resumed_exhausted("commands", "entries");
}
#[test]
fn does_no_resumed_directory_work_in_commands_after_reads_exhausted() {
    check_resumed_exhausted("commands", "reads");
}
#[test]
fn does_no_resumed_directory_work_in_one_level_after_folders_exhausted() {
    check_resumed_exhausted("one-level", "folders");
}
#[test]
fn does_no_resumed_directory_work_in_one_level_after_entries_exhausted() {
    check_resumed_exhausted("one-level", "entries");
}
#[test]
fn does_no_resumed_directory_work_in_one_level_after_reads_exhausted() {
    check_resumed_exhausted("one-level", "reads");
}

// charges a skill directory once when sibling aliases cannot change its rows
#[test]
fn charges_a_skill_directory_once_when_sibling_aliases_cannot_change_its_rows() {
    let dir = temp();
    let root = dir.path();
    let directory = root.join("original");
    put(
        &directory.join("SKILL.md"),
        "---\nname: declared\ndescription: Present\n---\n",
    );
    symlink(&directory, root.join("first")).expect("symlink");
    symlink(&directory, root.join("second")).expect("symlink");
    let mut budget = WalkBudget {
        folders: 32,
        entries: 32,
        reads: 8,
    };
    let rules = WalkRules {
        ignore_files: false,
        unique_folders: true,
        ..recursive_rules()
    };
    let rows = walk_skills(root, &rules, Some(&mut budget));
    let names: Vec<String> = rows.into_iter().map(|s| s.name).collect();
    assert_eq!(names, vec!["declared"]);
    assert_eq!(budget.reads, 7);
}

// preserves directory fallback names for nameless skill aliases
#[test]
fn preserves_directory_fallback_names_for_nameless_skill_aliases() {
    let dir = temp();
    let root = dir.path();
    let directory = root.join("original");
    put(
        &directory.join("SKILL.md"),
        "---\ndescription: Present\n---\n",
    );
    symlink(&directory, root.join("first")).expect("symlink");
    symlink(&directory, root.join("second")).expect("symlink");
    let rules = WalkRules {
        ignore_files: false,
        unique_folders: true,
        ..recursive_rules()
    };
    let mut names: Vec<String> = walk_skills(root, &rules, None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["first", "original", "second"]);
}

// bounds entry work in skills/commands/one-level even when linked folders repeat
#[test]
fn bounds_entry_work_in_skills_even_when_linked_folders_repeat() {
    let dir = temp();
    let root = dir.path();
    lattice(root);
    let mut budget = WalkBudget {
        folders: 4096,
        entries: 128,
        reads: 1024,
    };
    let rules = WalkRules {
        ignore_files: false,
        ..recursive_rules()
    };
    walk_skills(root, &rules, Some(&mut budget));
    assert!(budget.entries < 128);
}

#[test]
fn bounds_entry_work_in_commands_even_when_linked_folders_repeat() {
    let dir = temp();
    let root = dir.path();
    lattice(root);
    let mut budget = WalkBudget {
        folders: 4096,
        entries: 128,
        reads: 1024,
    };
    custom_commands(root, CommandSource::Skill, Some(&mut budget), None, false);
    assert!(budget.entries < 128);
}

#[test]
fn bounds_entry_work_in_one_level_even_when_linked_folders_repeat() {
    let dir = temp();
    let root = dir.path();
    lattice(root);
    for entry in 0..200 {
        put(&root.join(format!("plain-{entry}")), "");
    }
    let mut budget = WalkBudget {
        folders: 4096,
        entries: 128,
        reads: 1024,
    };
    let rules = WalkRules {
        depth: WalkDepth::One,
        ignore_files: false,
        ..recursive_rules()
    };
    walk_skills(root, &rules, Some(&mut budget));
    assert!(budget.entries < 128);
}

// bounds file reads in skills/commands independently of entries
#[test]
fn bounds_file_reads_in_skills_independently_of_entries() {
    let dir = temp();
    let root = dir.path();
    lattice(root);
    let mut budget = WalkBudget {
        folders: 4096,
        entries: 32768,
        reads: 16,
    };
    let rules = WalkRules {
        loose_markdown: LooseMarkdown::Nested,
        require_description: false,
        ignore_files: false,
        ..recursive_rules()
    };
    walk_skills(root, &rules, Some(&mut budget));
    assert_eq!(budget.reads, 0);
}

#[test]
fn bounds_file_reads_in_commands_independently_of_entries() {
    let dir = temp();
    let root = dir.path();
    lattice(root);
    let mut budget = WalkBudget {
        folders: 4096,
        entries: 32768,
        reads: 16,
    };
    let rows = custom_commands(root, CommandSource::Skill, Some(&mut budget), None, false);
    assert!(!rows.is_empty());
    assert!(rows.len() <= 16);
    assert_eq!(budget.reads, 0);
}

// shares the read allowance across claude discovery roots
#[test]
fn shares_the_read_allowance_across_claude_discovery_roots() {
    let dir = temp();
    let home = dir.path();
    let project = home.join("repo");
    put(&project.join(".git"), "");
    lattice(&home.join(".claude/commands"));
    lattice(&project.join(".claude/commands"));
    lattice(&home.join(".claude/skills"));
    lattice(&project.join(".claude/skills"));
    for base in [home, project.as_path()] {
        put(
            &base.join(".claude/skills/7/SKILL.md"),
            "---\ndescription: Leaf\n---\nBody\n",
        );
    }
    let ctx = AgentCommandContext {
        home: home.to_string_lossy().into_owned(),
        cwd: Some(project.to_string_lossy().into_owned()),
        repo_root: Some(project.to_string_lossy().into_owned()),
        env: None,
        roots: ProcessRoots::default(),
        version: None,
        server_env: Some(HashMap::new()),
    };
    let rows = ovis_skills_scanner::claude::discover(&ctx);
    let non_builtin = rows
        .iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .count();
    assert!(non_builtin > 0);
    assert!(non_builtin <= create_walk_budget().reads as usize);
}

fn check_ordinary_skills(count: usize, require_description: bool) {
    let dir = temp();
    let root = dir.path();
    let names: Vec<String> = (0..count).map(|i| format!("skill-{i:04}")).collect();
    for name in &names {
        put(
            &root.join(name).join("SKILL.md"),
            &format!("---\nname: {name}\ndescription: Present\n---\nBody\n"),
        );
    }
    let rules = WalkRules {
        require_description,
        ..recursive_rules()
    };
    let mut got: Vec<String> = walk_skills(root, &rules, None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    got.sort();
    assert_eq!(got, names);
}

#[test]
fn lists_all_300_ordinary_skills_with_require_description_true() {
    check_ordinary_skills(300, true);
}
#[test]
fn lists_all_300_ordinary_skills_with_require_description_false() {
    check_ordinary_skills(300, false);
}
#[test]
fn lists_all_1500_ordinary_skills_with_require_description_true() {
    check_ordinary_skills(1500, true);
}
#[test]
fn lists_all_1500_ordinary_skills_with_require_description_false() {
    check_ordinary_skills(1500, false);
}

fn check_ordered_command_prefix_claude(count: usize) {
    let dir = temp();
    let home = dir.path();
    let project = home.join("repo");
    let commands_dir = project.join(".claude/commands");
    put(&project.join(".git"), "");
    for index in 0..count {
        let hidden = index == 1 || index == 4095;
        put(
            &commands_dir.join(format!("task-{index:04}.md")),
            &format!(
                "---\nuser-invocable: {}\ntriggers: [{}]\n---\nBody\n",
                !hidden,
                if hidden { "model" } else { "user" }
            ),
        );
    }
    let expected: Vec<String> = fs::read_dir(&commands_dir)
        .expect("read_dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .take(create_walk_budget().reads as usize)
        .filter(|name| name != "task-0001.md" && name != "task-4095.md")
        .map(|name| name.strip_suffix(".md").unwrap().to_string())
        .collect();

    let ctx = AgentCommandContext {
        home: home.to_string_lossy().into_owned(),
        cwd: Some(project.to_string_lossy().into_owned()),
        repo_root: Some(project.to_string_lossy().into_owned()),
        env: None,
        roots: ProcessRoots::default(),
        version: None,
        server_env: Some(HashMap::new()),
    };
    let rows = ovis_skills_scanner::claude::discover(&ctx);
    let got: Vec<String> = rows
        .into_iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .map(|r| r.name)
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn retains_an_ordered_command_prefix_for_claude_with_513_files() {
    check_ordered_command_prefix_claude(513);
}
#[test]
fn retains_an_ordered_command_prefix_for_claude_with_1024_files() {
    check_ordered_command_prefix_claude(1024);
}
#[test]
fn retains_an_ordered_command_prefix_for_claude_with_4097_files() {
    check_ordered_command_prefix_claude(4097);
}

// keeps one-level names, whole descriptions, and body fallbacks
#[test]
fn keeps_one_level_names_whole_descriptions_and_body_fallbacks() {
    let dir = temp();
    let root = dir.path();
    let long_desc = "x".repeat(150);
    put(
        &root.join("named/SKILL.md"),
        &format!("---\nname: valid:name\ndescription: {long_desc}\n---\n"),
    );
    put(
        &root.join("fallback/SKILL.md"),
        "---\nname: invalid name\n---\nBody fallback\n",
    );
    put(
        &root.join("group/deep/SKILL.md"),
        "---\ndescription: Deep\n---\n",
    );
    put(&root.join("loose.md"), "---\ndescription: Loose\n---\n");
    let mut got: Vec<(String, String)> = walk_skills(root, &one_rules(), None)
        .into_iter()
        .map(|s| (s.name, s.description))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("fallback".to_string(), "Body fallback".to_string()),
            ("valid:name".to_string(), long_desc),
        ]
    );
}

// uses the name from a BOM-prefixed one-level skill header
#[test]
fn uses_the_name_from_a_bom_prefixed_one_level_skill_header() {
    let dir = temp();
    let root = dir.path();
    put(
        &root.join("folder/SKILL.md"),
        "\u{FEFF}---\r\nname: declared\r\ndescription: Present\r\n---\r\n",
    );
    let names: Vec<String> = walk_skills(root, &one_rules(), None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["declared"]);
}

// distinguishes root and nested loose markdown and stops at declared skills
#[test]
fn distinguishes_root_and_nested_loose_markdown_and_stops_at_declared_skills() {
    let dir = temp();
    let root = dir.path();
    put(
        &root.join("root.md"),
        "---\nname: root\ndescription: Root\n---\n",
    );
    put(
        &root.join("group/inner.md"),
        "---\nname: nested\ndescription: Nested\n---\n",
    );
    put(
        &root.join("declared/SKILL.md"),
        "---\nname: declared\ndescription: Declared\n---\n",
    );
    put(
        &root.join("declared/hidden/SKILL.md"),
        "---\nname: hidden\ndescription: Hidden\n---\n",
    );

    let mut r1: Vec<String> = walk_skills(root, &recursive_rules(), None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    r1.sort();
    assert_eq!(r1, vec!["declared", "root"]);

    let nested_rules = WalkRules {
        loose_markdown: LooseMarkdown::Nested,
        ..recursive_rules()
    };
    let mut r2: Vec<String> = walk_skills(root, &nested_rules, None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    r2.sort();
    assert_eq!(r2, vec!["declared", "nested"]);

    let none_rules = WalkRules {
        loose_markdown: LooseMarkdown::None,
        ..recursive_rules()
    };
    let r3: Vec<String> = walk_skills(root, &none_rules, None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(r3, vec!["declared"]);
}

// honors ignores, skip names, symlinks, and the description requirement
#[test]
fn honors_ignores_skip_names_symlinks_and_the_description_requirement() {
    let dir = temp();
    let root = dir.path();
    for name in ["keep", "ignored", "skipped", ".hidden", "node_modules"] {
        put(
            &root.join(name).join("SKILL.md"),
            &format!("---\nname: {name}\ndescription: Present\n---\n"),
        );
    }
    put(
        &root.join("blank/SKILL.md"),
        "---\ndescription: \" \"\n---\n",
    );
    put(
        &root.join("missing/SKILL.md"),
        "---\nname: missing\n---\nBody\n",
    );
    put(&root.join(".ignore"), "ignored/\n");
    symlink(".", root.join("cycle")).expect("symlink");
    symlink("absent", root.join("broken")).expect("symlink");

    let skip = |name: &str| name == "skipped";
    let rec = WalkRules {
        skip_names: Some(&skip),
        ..recursive_rules()
    };
    let got: Vec<String> = walk_skills(root, &rec, None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(got, vec!["keep"]);

    let one = WalkRules {
        skip_names: Some(&skip),
        ..one_rules()
    };
    assert!(
        walk_skills(root, &one, None)
            .iter()
            .any(|s| s.name == "ignored")
    );
}

// reads complete UTF-8 YAML metadata and rejects malformed frontmatter
#[test]
fn reads_complete_utf8_yaml_metadata_and_rejects_malformed_frontmatter() {
    let dir = temp();
    let root = dir.path();
    let path = root.join("SKILL.md");
    let desc = "한".repeat(3000);
    put(
        &path,
        &format!(
            "\u{FEFF}---\r\nname: full\r\ndescription: {desc}\r\nuser-invocable: false\r\n---\r\nBody\n"
        ),
    );
    let fm = read_frontmatter(&path, None).expect("frontmatter");
    assert_eq!(
        serde_json::Value::Object(fm),
        json!({ "name": "full", "description": desc, "user-invocable": false })
    );
    put(&root.join("bad.md"), "---\ndescription: [\n---\n");
    assert!(read_frontmatter(&root.join("bad.md"), None).is_none());
    assert!(read_frontmatter(&root.join("absent.md"), None).is_none());
}

// reads a bounded prefix of regular files only, so a huge or device skill cannot stall discovery
#[test]
fn reads_a_bounded_prefix_of_regular_files_only() {
    let dir = temp();
    let root = dir.path();
    let huge_body = format!(
        "---\ndescription: huge\n{}---\nbody",
        "x: y\n".repeat(100_000)
    );
    put(&root.join("huge/SKILL.md"), &huge_body);
    put(
        &root.join("small/SKILL.md"),
        "---\ndescription: small\n---\nbody",
    );
    fs::create_dir_all(root.join("device")).expect("mkdir");
    symlink("/dev/zero", root.join("device/SKILL.md")).expect("symlink");
    assert!(read_frontmatter(&root.join("device/SKILL.md"), None).is_none());
    assert!(read_frontmatter(&root.join("huge/SKILL.md"), None).is_none());

    let req = WalkRules {
        require_description: true,
        ..one_rules()
    };
    let got: Vec<String> = walk_skills(root, &req, None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(got, vec!["small"]);

    let mut all: Vec<String> = walk_skills(root, &one_rules(), None)
        .into_iter()
        .map(|s| s.name)
        .collect();
    all.sort();
    assert_eq!(all, vec!["huge", "small"]);
}

// leaves empty homes at builtins and unimplemented sources empty
#[test]
fn leaves_empty_homes_at_builtins_and_unimplemented_sources_empty() {
    let dir = temp();
    let home = dir.path().to_string_lossy().into_owned();
    for agent in ["claude", "codex", "pi", "omp", "agy"] {
        let rows = pane_commands(
            Some(agent),
            Some(&home),
            &home,
            ProcessRoots::default(),
            None,
            Some(HashMap::new()),
        );
        assert!(rows.iter().all(|r| r.source == CommandSource::Builtin));
    }
    let opencode = pane_commands(
        Some("opencode"),
        Some(&home),
        &home,
        ProcessRoots::default(),
        None,
        Some(HashMap::new()),
    );
    let builtin_names: Vec<String> = opencode
        .iter()
        .filter(|r| r.source == CommandSource::Builtin)
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(
        builtin_names,
        vec![
            "agents",
            "compact",
            "connect",
            "copy",
            "debug",
            "diff",
            "editor",
            "exit",
            "export",
            "fork",
            "help",
            "init",
            "mcps",
            "models",
            "move",
            "new",
            "org",
            "redo",
            "rename",
            "review",
            "sessions",
            "skills",
            "status",
            "themes",
            "thinking",
            "timeline",
            "timestamps",
            "undo",
            "update",
            "variants",
            "warp",
            "workspaces",
        ]
    );
    let non_builtin: Vec<(&str, CommandSource, Option<CommandOrigin>)> = opencode
        .iter()
        .filter(|r| r.source != CommandSource::Builtin)
        .map(|r| (r.name.as_str(), r.source, r.origin))
        .collect();
    assert_eq!(
        non_builtin,
        vec![(
            "customize-opencode",
            CommandSource::Skill,
            Some(CommandOrigin::Bundled)
        )]
    );
}

// stops at the nearest .git file / directory
#[test]
fn stops_at_the_nearest_git_file() {
    let dir = temp();
    let home = dir.path();
    let repo = home.join("repo");
    let cwd = repo.join("sub/deep");
    fs::create_dir_all(&cwd).expect("mkdir");
    put(&repo.join(".git"), "gitdir: /fixture");
    assert_eq!(
        ancestors_to_repo_root(
            &cwd.to_string_lossy(),
            Some(&home.to_string_lossy()),
            "linux"
        ),
        vec![
            cwd.to_string_lossy().into_owned(),
            repo.join("sub").to_string_lossy().into_owned(),
            repo.to_string_lossy().into_owned(),
        ]
    );
}

#[test]
fn stops_at_the_nearest_git_directory() {
    let dir = temp();
    let home = dir.path();
    let repo = home.join("repo");
    let cwd = repo.join("sub/deep");
    fs::create_dir_all(&cwd).expect("mkdir");
    fs::create_dir_all(repo.join(".git")).expect("mkdir");
    assert_eq!(
        ancestors_to_repo_root(
            &cwd.to_string_lossy(),
            Some(&home.to_string_lossy()),
            "linux"
        ),
        vec![
            cwd.to_string_lossy().into_owned(),
            repo.join("sub").to_string_lossy().into_owned(),
            repo.to_string_lossy().into_owned(),
        ]
    );
}

// never includes home or its repository and falls back to cwd without a boundary
#[test]
fn never_includes_home_or_its_repository_and_falls_back_to_cwd() {
    let dir = temp();
    let home = dir.path();
    let cwd = home.join("sub/deep");
    fs::create_dir_all(&cwd).expect("mkdir");
    put(&home.join(".git"), "gitdir: /fixture");
    let home_s = home.to_string_lossy();
    let cwd_s = cwd.to_string_lossy();
    assert_eq!(
        ancestors_to_repo_root(&cwd_s, Some(&home_s), "linux"),
        vec![cwd_s.into_owned()]
    );
    assert!(ancestors_to_repo_root(&home_s, Some(&home_s), "linux").is_empty());
    let parent = home.parent().unwrap().to_string_lossy().into_owned();
    assert!(ancestors_to_repo_root(&parent, Some(&home_s), "linux").is_empty());
}

// finds the user's home without HOME, as native Windows starts it
#[test]
fn finds_the_users_home_without_home_as_native_windows_starts_it() {
    let env1 = HashMap::from([
        ("HOME".into(), "/home/user".into()),
        ("USERPROFILE".into(), "C:\\Users\\user".into()),
    ]);
    assert_eq!(user_home(&env1, "win32", Some("/os")), "C:\\Users\\user");
    let env2 = HashMap::from([("HOME".into(), "/home/user".into())]);
    assert_eq!(user_home(&env2, "win32", Some("/os")), "/home/user");
    let env3 = HashMap::from([
        ("HOME".into(), "".into()),
        ("USERPROFILE".into(), "C:\\Users\\user".into()),
    ]);
    assert_eq!(user_home(&env3, "win32", Some("/os")), "C:\\Users\\user");
    let empty = HashMap::new();
    assert_eq!(user_home(&empty, "win32", Some("/os-home")), "/os-home");
    assert_eq!(user_home(&empty, "linux", Some("/os-home")), "");
    let env4 = HashMap::from([
        ("HOME".into(), "".into()),
        ("USERPROFILE".into(), "/profile".into()),
    ]);
    assert_eq!(user_home(&env4, "linux", Some("/os-home")), "");
}

// falls back to USERPROFILE when HOME is unset on Windows
#[test]
fn falls_back_to_userprofile_when_home_is_unset_on_windows() {
    let dir = temp();
    let home = dir.path();
    let repo = home.join("repo");
    let cwd = repo.join("sub");
    fs::create_dir_all(&cwd).expect("mkdir");
    fs::create_dir_all(repo.join(".git")).expect("mkdir");
    let env = HashMap::from([("USERPROFILE".into(), home.to_string_lossy().into_owned())]);
    let resolved_home = user_home(&env, "win32", None);
    assert_eq!(
        ancestors_to_repo_root(&cwd.to_string_lossy(), Some(&resolved_home), "win32"),
        vec![
            cwd.to_string_lossy().into_owned(),
            repo.to_string_lossy().into_owned(),
        ]
    );
    assert!(
        ancestors_to_repo_root(&home.to_string_lossy(), Some(&resolved_home), "win32").is_empty()
    );
}

// meets a home in another letter case on Windows, from below it and from above it
#[test]
fn meets_a_home_in_another_letter_case_on_windows() {
    let dir = temp();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).expect("mkdir");
    let home = root.join("Home");
    let cwd = home.join("work");
    fs::create_dir_all(&cwd).expect("mkdir");

    let root_s = root.to_string_lossy().into_owned();
    let home_s = home.to_string_lossy().into_owned();
    let cwd_s = cwd.to_string_lossy().into_owned();

    assert_eq!(
        ancestors_to_repo_root(&cwd_s, Some(&home_s.to_uppercase()), "win32"),
        vec![cwd_s.clone()]
    );
    assert!(ancestors_to_repo_root(&root_s, Some(&home_s.to_uppercase()), "win32").is_empty());
    assert!(ancestors_to_repo_root(&root_s.to_uppercase(), Some(&home_s), "win32").is_empty());

    assert_eq!(
        ancestors_to_repo_root(&cwd_s, Some(&home_s.to_uppercase()), "linux"),
        vec![cwd_s, home_s, root_s.clone()]
    );
    assert_eq!(
        ancestors_to_repo_root(
            &root_s,
            Some(&home.to_string_lossy().to_uppercase()),
            "linux"
        ),
        vec![root_s]
    );
}

#[test]
fn parses_jsonc_and_read_json_sync() {
    let v = parse_jsonc(
        "\u{FEFF}{\n// line\n\"a\": \"https://x/*y*/\", /* block */ \"b\": [1, 2,],}\n",
    )
    .expect("jsonc");
    assert_eq!(v, json!({"a": "https://x/*y*/", "b": [1, 2]}));
    assert!(parse_jsonc("/* unclosed").is_err());

    let dir = temp();
    let p = dir.path().join("x.json");
    put(&p, "{\"ok\": true}");
    assert_eq!(read_json_sync(&p), Some(json!({"ok": true})));
    assert_eq!(read_json_sync(&dir.path().join("missing.json")), None);
}
