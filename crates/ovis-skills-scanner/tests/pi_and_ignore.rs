//! Unit & integration tests for `pi` and `skill_ignore`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use ovis_skills_scanner::pi;
use ovis_skills_scanner::skill_ignore::SkillIgnore;
use ovis_skills_scanner::types::{
    CommandForm, CommandFormMatch, CommandInteraction, CommandOrigin, CommandSource,
    CommandVisibility, PinVersion, ProcessRoots, pane_commands,
};

fn put(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

// =========================================================================
// skill_ignore unit tests
// =========================================================================

#[test]
fn skill_ignore_handles_comments_blanks_negation_and_trailing_spaces() {
    let mut matcher = SkillIgnore::new();
    matcher.add(
        "# comment\n   \n*.log\n!important.log\ndir_only/\nescaped\\ \n\\#hash.txt\n\\!bang.txt\n",
        "",
    );
    assert!(matcher.ignores("a.log"));
    assert!(matcher.ignores("sub/b.log"));
    assert!(!matcher.ignores("important.log"));
    assert!(matcher.ignores("dir_only/"));
    assert!(matcher.ignores("dir_only/file.txt"));
    assert!(!matcher.ignores("dir_only"));
    assert!(matcher.ignores("escaped "));
    assert!(matcher.ignores("#hash.txt"));
    assert!(matcher.ignores("!bang.txt"));
}

#[test]
fn skill_ignore_anchored_and_double_star_patterns() {
    let mut matcher = SkillIgnore::new();
    matcher.add(
        "/root-only.md\nnested/path.md\n**/deep/*.md\na/**/b\nprefix/**\nfile?.txt\n[a-c]*.txt\n",
        "",
    );
    assert!(matcher.ignores("root-only.md"));
    assert!(!matcher.ignores("sub/root-only.md"));
    assert!(matcher.ignores("nested/path.md"));
    assert!(!matcher.ignores("x/nested/path.md"));
    assert!(matcher.ignores("deep/x.md"));
    assert!(matcher.ignores("x/y/deep/z.md"));
    assert!(matcher.ignores("a/b"));
    assert!(matcher.ignores("a/x/y/b"));
    assert!(matcher.ignores("prefix/anything/here"));
    assert!(matcher.ignores("file1.txt"));
    assert!(!matcher.ignores("file12.txt"));
    assert!(matcher.ignores("b_ok.txt"));
    assert!(!matcher.ignores("d_no.txt"));
}

#[test]
fn skill_ignore_parent_directory_exclusion_blocks_child_re_inclusion() {
    let mut matcher = SkillIgnore::new();
    matcher.add("build/\n!build/keep.md\n", "");
    assert!(matcher.ignores("build/keep.md"));
}

#[test]
fn skill_ignore_prefix_scoping_matches_subdirectory_rules() {
    let mut matcher = SkillIgnore::new();
    matcher.add("*.tmp\nsecret/\n", "");
    matcher.add("local.md\n!keep.tmp\n", "sub/");

    assert!(matcher.ignores("foo.tmp"));
    assert!(matcher.ignores("secret/SKILL.md"));
    assert!(matcher.ignores("sub/local.md"));
    assert!(!matcher.ignores("local.md"));
    assert!(!matcher.ignores("sub/keep.tmp"));
    assert!(matcher.ignores("keep.tmp"));
}

#[test]
fn skill_ignore_case_insensitive_and_trailing_unquoted_spaces() {
    let mut matcher = SkillIgnore::new();
    matcher.add("FOO.md   \n", "");
    assert!(matcher.ignores("foo.md"));
    assert!(matcher.ignores("FOO.MD"));
    assert!(!matcher.ignores("foo.md   "));
}

// =========================================================================
// pi unit & integration tests
// =========================================================================

#[test]
fn pi_gates_project_skills_and_prompts_on_trust_json_or_default_project_trust() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("repo");
    let cwd = repo.join("sub");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    put(
        &home.join(".pi/agent/skills/user-skill/SKILL.md"),
        "---\nname: user-skill\ndescription: User skill desc.\n---\nBody",
    );
    put(
        &repo.join(".pi/skills/proj-skill/SKILL.md"),
        "---\nname: proj-skill\ndescription: Project skill desc.\n---\nBody",
    );
    put(
        &cwd.join(".agents/skills/agent-skill/SKILL.md"),
        "---\nname: agent-skill\ndescription: Agent skill desc.\n---\nBody",
    );
    put(
        &home.join(".pi/agent/prompts/review.md"),
        "---\ndescription: Review code\n---\nBody",
    );
    put(
        &cwd.join(".pi/prompts/local-prompt.md"),
        "Local prompt first line",
    );

    let cwd_s = s(&cwd);
    let home_s = s(home);

    // Untrusted by default: only user skills & user prompts appear
    let untrusted = pane_commands(
        Some("pi"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let untrusted_skills: Vec<&str> = untrusted
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(untrusted_skills, vec!["skill:user-skill"]);
    assert!(untrusted.iter().any(|r| r.name == "review"));
    assert!(!untrusted.iter().any(|r| r.name == "local-prompt"));

    // Trust repo via trust.json (nearest ancestor decision applies to cwd)
    put(
        &home.join(".pi/agent/trust.json"),
        &serde_json::json!({ s(&repo): true }).to_string(),
    );
    let trusted = pane_commands(
        Some("pi"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let trusted_skills: Vec<(&str, Option<CommandOrigin>)> = trusted
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| (r.name.as_str(), r.origin))
        .collect();
    assert_eq!(
        trusted_skills,
        vec![
            ("skill:agent-skill", Some(CommandOrigin::Project)),
            ("skill:proj-skill", Some(CommandOrigin::Project)),
            ("skill:user-skill", Some(CommandOrigin::User)),
        ]
    );
    let local = trusted.iter().find(|r| r.name == "local-prompt").unwrap();
    assert_eq!(local.source, CommandSource::Project);
    assert_eq!(local.description, "Local prompt first line");

    // Closer decision on cwd=false overrides repo=true
    put(
        &home.join(".pi/agent/trust.json"),
        &serde_json::json!({ s(&repo): true, s(&cwd): false }).to_string(),
    );
    let denied = pane_commands(
        Some("pi"),
        Some(&cwd_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    assert!(!denied.iter().any(|r| r.name == "skill:proj-skill"));
    assert!(!denied.iter().any(|r| r.name == "local-prompt"));
}

#[test]
fn pi_honors_pi_coding_agent_dir_and_settings_skills_add_force_exclude() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let custom_agent = home.join("custom-pi");
    let extra_skills = home.join("extra-skills");
    let forced_skill = home.join("forced/forced.md");

    put(
        &custom_agent.join("skills/kept/SKILL.md"),
        "---\nname: kept\ndescription: Kept.\n---\n",
    );
    put(
        &custom_agent.join("skills/excluded-glob/SKILL.md"),
        "---\nname: excluded-glob\ndescription: Excluded by glob.\n---\n",
    );
    put(
        &custom_agent.join("skills/excluded-path/SKILL.md"),
        "---\nname: excluded-path\ndescription: Excluded by -path.\n---\n",
    );
    put(
        &extra_skills.join("from-extra/SKILL.md"),
        "---\nname: from-extra\ndescription: Extra.\n---\n",
    );
    put(
        &forced_skill,
        "---\nname: forced-one\ndescription: Forced in.\n---\n",
    );
    put(
        &custom_agent.join("settings.json"),
        &serde_json::json!({
            "skills": [
                "~/extra-skills",
                "!**/excluded-glob/**",
                format!("-{}", custom_agent.join("skills/excluded-path").display()),
                format!("+{}", forced_skill.display())
            ]
        })
        .to_string(),
    );

    let roots = ProcessRoots {
        environ: Some(vec![format!(
            "PI_CODING_AGENT_DIR={}",
            custom_agent.display()
        )]),
        ..Default::default()
    };
    let home_s = s(home);
    let commands = pane_commands(Some("pi"), None, &home_s, roots, None, None);
    let skill_names: Vec<&str> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(
        skill_names,
        vec!["skill:forced-one", "skill:from-extra", "skill:kept"]
    );
}

#[test]
fn pi_supports_default_project_trust_always_in_settings_json() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    put(
        &repo.join(".pi/skills/trusted-by-default/SKILL.md"),
        "---\nname: trusted-by-default\ndescription: Works.\n---\n",
    );
    put(
        &home.join(".pi/agent/settings.json"),
        r#"{"defaultProjectTrust": "always"}"#,
    );
    let repo_s = s(&repo);
    let home_s = s(home);
    let commands = pane_commands(
        Some("pi"),
        Some(&repo_s),
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    assert!(
        commands
            .iter()
            .any(|r| r.name == "skill:trusted-by-default"
                && r.origin == Some(CommandOrigin::Project))
    );
}

#[test]
fn pi_deduplicates_symlinked_skills_by_canonical_path_and_requires_description() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    put(
        &home.join(".pi/agent/skills/no-desc/SKILL.md"),
        "---\nname: no-desc\n---\nBody only\n",
    );
    put(
        &home.join(".pi/agent/skills/real/SKILL.md"),
        "---\nname: real\ndescription: Real.\n---\n",
    );
    fs::create_dir_all(home.join(".agents")).unwrap();
    symlink(home.join(".pi/agent/skills"), home.join(".agents/skills")).unwrap();

    let home_s = s(home);
    let commands = pane_commands(
        Some("pi"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    let skills: Vec<_> = commands
        .iter()
        .filter(|r| r.source == CommandSource::Skill)
        .collect();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "skill:real");
    assert_eq!(
        skills[0].id.as_deref(),
        Some(
            fs::canonicalize(home.join(".pi/agent/skills/real/SKILL.md"))
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
}

#[test]
fn pi_builtins_terminal_bound_agent_hidden_and_forms_match_catalog() {
    let src = pi::source();
    assert_eq!(src.pin, Some(PinVersion::Single("1.3.0")));
    assert!(src.builtins.contains(&"model".to_string()));
    assert_eq!(src.terminal_bound, vec!["tree".to_string()]);
    assert_eq!(
        src.agent_hidden,
        vec![
            "debug".to_string(),
            "arminsayshi".to_string(),
            "dementedelves".to_string()
        ]
    );
    assert_eq!(
        src.forms.get("model"),
        Some(&vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("pi-model".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ])
    );
    let dir = tempfile::tempdir().unwrap();
    let home_s = s(dir.path());
    let commands = pane_commands(
        Some("pi"),
        None,
        &home_s,
        ProcessRoots::default(),
        None,
        None,
    );
    assert_eq!(
        commands
            .iter()
            .find(|r| r.name == "tree")
            .unwrap()
            .visibility,
        Some(CommandVisibility::Terminal)
    );
    assert_eq!(
        commands
            .iter()
            .find(|r| r.name == "debug")
            .unwrap()
            .visibility,
        Some(CommandVisibility::AgentHidden)
    );
}
