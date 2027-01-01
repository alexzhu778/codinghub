use std::fs;
use std::path::Path;

use ovis_copilot_ops_and_skills::{
    COPILOT_AGENT_HIDDEN, COPILOT_CHAT_PALETTE_HIDDEN, COPILOT_DESCRIPTIONS, COPILOT_SKILLS_PIN,
    COPILOT_TERMINAL_BARE, copilot_command_source, discover_copilot_skills, project_folders,
};
use ovis_skills_scanner::types::{
    AgentCommandContext, CommandFormMatch, CommandInteraction, CommandOrigin, CommandSource,
    PinVersion,
};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(dir: &Path, frontmatter: &str, body: &str) {
    write_file(
        &dir.join("SKILL.md"),
        &format!("---\n{frontmatter}\n---\n{body}\n"),
    );
}

#[test]
fn catalog_builtins_hidden_and_forms_match_copilot_1_0_105() {
    let source = copilot_command_source();
    assert_eq!(source.pin, Some(PinVersion::Single(COPILOT_SKILLS_PIN)));
    assert_eq!(COPILOT_SKILLS_PIN, "1.0.105");
    assert_eq!(source.descriptions.len(), COPILOT_DESCRIPTIONS.len());
    assert_eq!(
        source.builtins.len(),
        COPILOT_DESCRIPTIONS.len() - COPILOT_AGENT_HIDDEN.len()
    );
    for hidden in COPILOT_AGENT_HIDDEN {
        assert!(!source.builtins.iter().any(|b| b == hidden));
        assert!(source.descriptions.contains_key(*hidden));
    }
    assert_eq!(
        source.chat_palette_hidden,
        COPILOT_CHAT_PALETTE_HIDDEN
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(source.forms.len(), COPILOT_TERMINAL_BARE.len());
    for bare in COPILOT_TERMINAL_BARE {
        let forms = &source.forms[*bare];
        assert_eq!(forms.len(), 2);
        assert_eq!(forms[0].match_kind, CommandFormMatch::Bare);
        assert_eq!(forms[0].interaction, CommandInteraction::Terminal);
        assert_eq!(forms[1].match_kind, CommandFormMatch::Other);
        assert_eq!(forms[1].interaction, CommandInteraction::Unknown);
    }
}

#[test]
fn boundary_project_folders_stops_at_git_root_or_home() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = home.join("work/repo");
    let nested = repo.join("packages/app");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();

    // Inside git repo: stops at repo root (does not walk up to work/ or home/)
    let in_repo = project_folders(nested.to_str().unwrap(), home.to_str().unwrap());
    assert_eq!(
        in_repo,
        vec![
            nested.to_string_lossy().into_owned(),
            repo.join("packages").to_string_lossy().into_owned(),
            repo.to_string_lossy().into_owned(),
        ]
    );

    // Outside git repo: walks up to home (included) and stops
    let outside = home.join("scratch/sub");
    fs::create_dir_all(&outside).unwrap();
    let out_repo = project_folders(outside.to_str().unwrap(), home.to_str().unwrap());
    assert_eq!(
        out_repo,
        vec![
            outside.to_string_lossy().into_owned(),
            home.join("scratch").to_string_lossy().into_owned(),
            home.to_string_lossy().into_owned(),
        ]
    );
}

#[test]
fn boundary_precedence_project_over_user_over_added_and_prefix_order() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = home.join("repo");
    fs::create_dir_all(cwd.join(".git")).unwrap();

    // Same skill name in .github, .agents, .claude, and user home -> .github wins
    write_skill(
        &cwd.join(".github/skills/shared"),
        "description: from-github",
        "",
    );
    write_skill(
        &cwd.join(".agents/skills/shared"),
        "description: from-agents",
        "",
    );
    write_skill(
        &cwd.join(".claude/skills/shared"),
        "description: from-claude",
        "",
    );
    write_skill(
        &home.join(".copilot/skills/shared"),
        "description: from-user",
        "",
    );
    // Unique skills across tiers
    write_skill(
        &cwd.join(".claude/skills/proj-claude"),
        "description: claude-proj",
        "",
    );
    write_skill(
        &home.join(".agents/skills/home-agents"),
        "description: agents-user",
        "",
    );

    let mut ctx = AgentCommandContext::new(home.to_string_lossy().into_owned());
    ctx.cwd = Some(cwd.to_string_lossy().into_owned());

    let found = discover_copilot_skills(&ctx);
    let names: Vec<_> = found.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["shared", "proj-claude", "home-agents"]);
    assert_eq!(found[0].description, "from-github");
    assert_eq!(found[0].origin, Some(CommandOrigin::Project));
    assert_eq!(found[0].source, CommandSource::Skill);
    assert_eq!(found[2].origin, Some(CommandOrigin::User));
}

#[test]
fn boundary_copilot_home_env_and_jsonc_settings() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let custom_home = tmp.path().join("custom-copilot");
    let cwd = home.join("proj");
    let extra_abs = tmp.path().join("extra-abs");
    fs::create_dir_all(cwd.join(".git")).unwrap();

    write_skill(
        &custom_home.join("skills/env-skill"),
        "description: from-env-home",
        "",
    );
    write_skill(
        &home.join("tilde-dir/tilde-skill"),
        "description: from-tilde",
        "",
    );
    write_skill(&extra_abs.join("abs-skill"), "description: from-abs", "");
    write_skill(
        &cwd.join("rel-skills/rel-skill"),
        "description: from-rel",
        "",
    );

    // JSONC with comments and trailing commas
    write_file(
        &custom_home.join("settings.json"),
        &format!(
            r#"{{
  // extra skill directories
  "skillDirectories": ["~/tilde-dir", "{}", "rel-skills",],
}}"#,
            extra_abs.to_string_lossy()
        ),
    );

    let mut ctx = AgentCommandContext::new(home.to_string_lossy().into_owned());
    ctx.cwd = Some(cwd.to_string_lossy().into_owned());
    ctx.env = Some(vec![format!("COPILOT_HOME={}", custom_home.display())]);

    let found = discover_copilot_skills(&ctx);
    let names: Vec<_> = found.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["env-skill", "tilde-skill", "abs-skill", "rel-skill"]
    );

    // Without cwd, relative skillDirectories entry is skipped
    ctx.cwd = None;
    let no_cwd = discover_copilot_skills(&ctx);
    let names_no_cwd: Vec<_> = no_cwd.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names_no_cwd, vec!["env-skill", "tilde-skill", "abs-skill"]);
}

#[test]
fn boundary_disabled_non_invocable_and_builtin_shadowing() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = home.join("proj");
    fs::create_dir_all(cwd.join(".git")).unwrap();

    write_file(
        &home.join(".copilot/settings.json"),
        r#"{"disabledSkills": ["blocked-skill"]}"#,
    );

    // Higher-priority project skill with user-invocable: false blocks lower-priority user skill!
    write_skill(
        &cwd.join(".github/skills/hidden-by-proj"),
        "description: hidden\nuser-invocable: false",
        "",
    );
    write_skill(
        &home.join(".copilot/skills/hidden-by-proj"),
        "description: should-be-blocked",
        "",
    );

    // String "false" for user-invocable also hides
    write_skill(
        &home.join(".copilot/skills/str-false"),
        "description: hidden\nuser-invocable: \"false\"",
        "",
    );

    // Disabled skill
    write_skill(
        &home.join(".copilot/skills/blocked-skill"),
        "description: disabled",
        "",
    );

    // Builtins (including agentHidden like "rewind") are never listed as skills
    write_skill(
        &home.join(".copilot/skills/model"),
        "description: shadows-builtin",
        "",
    );
    write_skill(
        &home.join(".copilot/skills/rewind"),
        "description: shadows-hidden-builtin",
        "",
    );

    // Valid skill
    write_skill(
        &home.join(".copilot/skills/valid-one"),
        "description: ok",
        "",
    );

    let mut ctx = AgentCommandContext::new(home.to_string_lossy().into_owned());
    ctx.cwd = Some(cwd.to_string_lossy().into_owned());
    let found = discover_copilot_skills(&ctx);
    let names: Vec<_> = found.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["valid-one"]);
}

#[test]
fn boundary_frontmatter_name_missing_frontmatter_and_file_root() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = home.join("proj");
    fs::create_dir_all(cwd.join(".git")).unwrap();

    // A root that is a regular file is skipped cleanly without aborting
    write_file(&cwd.join(".github/skills"), "not a directory");

    // SKILL.md without frontmatter is skipped
    write_file(
        &home.join(".copilot/skills/no-fm/SKILL.md"),
        "# No frontmatter\n",
    );

    // Frontmatter `name` with internal whitespace falls back to folder name
    write_skill(
        &home.join(".copilot/skills/folder-fallback"),
        "name: has space\ndescription: fallback",
        "",
    );

    // Frontmatter `name` single token overrides folder name
    write_skill(
        &home.join(".copilot/skills/dir-name"),
        "name: custom-token\ndescription: renamed",
        "",
    );

    let mut ctx = AgentCommandContext::new(home.to_string_lossy().into_owned());
    ctx.cwd = Some(cwd.to_string_lossy().into_owned());
    let found = discover_copilot_skills(&ctx);
    let names: Vec<_> = found.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["custom-token", "folder-fallback"]);
}

#[test]
fn boundary_recursive_nested_skills_and_no_loose_markdown() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");

    // Nested skill discovered recursively
    write_skill(
        &home.join(".copilot/skills/group/sub/nested-skill"),
        "description: deep",
        "",
    );
    // Loose markdown ignored because looseMarkdown is "none"
    write_file(
        &home.join(".copilot/skills/loose.md"),
        "---\ndescription: loose\n---\nbody\n",
    );

    let ctx = AgentCommandContext::new(home.to_string_lossy().into_owned());
    let found = discover_copilot_skills(&ctx);
    let names: Vec<_> = found.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["nested-skill"]);
}
