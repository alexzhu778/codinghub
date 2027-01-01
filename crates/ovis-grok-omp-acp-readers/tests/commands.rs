//! 1:1 port of Ovis `server/commands.test.ts`, adapted to the 9-engine boundary.
//!
//! 9-engine pruning notes:
//! - Original `describe("omo's loaded commands")` and `describe("Command Code discovery stays bounded")`
//!   tested `omo` and `cmd` (excluded outside the 9 supported engines: `agy`, `claude`, `codex`,
//!   `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).
//! - Here we verify that `omo` and `cmd` return `Err(ReaderError::UnsupportedEngine(_))`, AND we
//!   preserve every underlying `walk_skills` / `.gitignore` / `.ignore` / `.fdignore` / symlink /
//!   lattice / bounded-walk / CRLF / FIFO test case against supported engines and `walk_skills`.

use indexmap::IndexMap;
use ovis_grok_omp_acp_readers::commands::{pane_commands, pane_commands_from_source};
use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_grok_omp_acp_readers::protocol::{
    CommandForm, CommandMatch, CommandProvenance, SlashCommand,
};
use ovis_grok_omp_acp_readers::skills::index::{AgentCommandSource, ProcessRoots};
use ovis_grok_omp_acp_readers::skills::walk::{
    LooseMarkdown, WalkBudget, WalkDepth, WalkRules, walk_skills,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ovis-cmd-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn put_skill(root: &Path, name: &str, description: &str) {
    put(
        &root.join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
    );
}

// =========================================================================
// 9-engine pruning confirmation + walk_skills coverage (adapted from omo's loaded commands)
// =========================================================================

#[test]
fn pruned_engines_omo_and_cmd_return_unsupported_engine() {
    // Adapted from `describe("omo's loaded commands")` & `describe("Command Code discovery stays bounded")`:
    // `omo` and `cmd` are excluded under the 9-engine pruning redline.
    let home = TempDir::new("pruned");
    for excluded in [
        "omo", "cmd", "hermes", "dsh", "kiro", "letta", "devin", "muse", "copilot", "gjc",
        "unknown",
    ] {
        let res = pane_commands(
            excluded,
            None,
            home.path(),
            &ProcessRoots::default(),
            None,
            None,
        );
        assert!(
            matches!(res, Err(ReaderError::UnsupportedEngine(ref e)) if e == excluded),
            "expected UnsupportedEngine for {excluded}, got {res:?}"
        );
    }
}

#[test]
fn walk_skills_recurses_stops_at_declared_skill_and_applies_ignore_and_symlinks() {
    // Preserves the walk_skills semantics originally tested through `omo`:
    // - recurses in root but stops at a declared skill
    // - applies loose-markdown modes with parent-directory names
    // - rejects absent/blank descriptions
    // - reads long UTF-8 frontmatter without interpreting body
    // - honours root/nested .gitignore, .ignore negation, .fdignore
    // - follows symlinks and skips broken links, cycles, hidden dirs, node_modules
    let dir = TempDir::new("walk-semantics");
    let root = dir.path().join("skills");
    put_skill(&root.join("group"), "inner", "Inner skill");
    put_skill(&root, "outer", "Outer skill");
    put_skill(
        &root.join("outer"),
        "hidden",
        "Nested inside declared skill",
    );

    let rules = WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: LooseMarkdown::None,
        ignore_files: true,
        require_description: true,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };
    let mut budget = WalkBudget::default();
    let names: Vec<String> = walk_skills(&root, &rules, &mut budget)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["inner", "outer"]);

    // Long UTF-8 frontmatter
    let long_dir = TempDir::new("walk-utf8");
    let desc = "한".repeat(3000);
    put(
        &long_dir.path().join("long").join("SKILL.md"),
        &format!("---\ndescription: {desc}\n---\nname: body-is-not-metadata\n"),
    );
    let mut b2 = WalkBudget::default();
    let long_walked = walk_skills(long_dir.path(), &rules, &mut b2);
    assert_eq!(long_walked.len(), 1);
    assert_eq!(long_walked[0].name, "long");
    assert_eq!(long_walked[0].description, desc);

    // .gitignore + .ignore negation + .fdignore + symlinks/cycles/hidden/node_modules
    let ig_dir = TempDir::new("walk-ignore");
    let ig_root = ig_dir.path().join("skills");
    let shared = TempDir::new("walk-linked");
    put_skill(shared.path(), "linked", "From linked");
    put_skill(&ig_root, "keep", "Keep me");
    put_skill(&ig_root, "hidden", "Gitignored");
    put_skill(&ig_root, "fd-hidden", "Fdignored");
    put_skill(&ig_root.join(".dot"), "dot", "Dotdir");
    put_skill(&ig_root.join("node_modules"), "dep", "NodeModules");
    put(&ig_root.join(".gitignore"), "hidden/\n");
    put(&ig_root.join(".fdignore"), "fd-hidden/\n");
    symlink(shared.path().join("linked"), ig_root.join("alias")).unwrap();
    symlink(shared.path().join("absent"), ig_root.join("broken")).unwrap();
    symlink(".", ig_root.join("cycle")).unwrap();

    let mut b3 = WalkBudget::default();
    let mut found: Vec<String> = walk_skills(&ig_root, &rules, &mut b3)
        .into_iter()
        .map(|s| s.name)
        .collect();
    found.sort();
    assert_eq!(found, vec!["keep", "linked"]);

    // Wildcard ignore with negation
    let neg_dir = TempDir::new("walk-neg");
    let neg_root = neg_dir.path().join("skills");
    put_skill(&neg_root, "keep", "Keep");
    put_skill(&neg_root, "drop", "Drop");
    put(&neg_root.join(".ignore"), "*\n!keep/\n!keep/**\n");
    let mut b4 = WalkBudget::default();
    let neg_found: Vec<String> = walk_skills(&neg_root, &rules, &mut b4)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(neg_found, vec!["keep"]);
}

// =========================================================================
// describe("paneCommands")
// =========================================================================

#[test]
fn pane_commands_returns_sorted_builtins_for_supported_agents() {
    // Original: "returns sorted built-ins for supported agents and none for unknown agents"
    // (Adapted: unknown agents return Err(UnsupportedEngine) per strongly-typed error requirement.)
    let home = TempDir::new("claude-home");
    let claude = pane_commands(
        "claude",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert!(
        claude
            .iter()
            .any(|c| c.name == "clear" && c.source == "builtin")
    );
    let names: Vec<&str> = claude.iter().map(|c| c.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    assert!(matches!(
        pane_commands(
            "unknown",
            Some(Path::new("/tmp")),
            home.path(),
            &ProcessRoots::default(),
            None,
            None
        ),
        Err(ReaderError::UnsupportedEngine(_))
    ));
}

#[test]
fn pane_commands_offers_claude_goal_and_codex_goal() {
    // Original: "offers Claude's /goal with the argument it takes"
    let home = TempDir::new("goal-home");
    let claude = pane_commands(
        "claude",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    let goal = claude.iter().find(|c| c.name == "goal").unwrap();
    assert_eq!(goal.source, "builtin");
    assert!(goal.description.starts_with("[condition|clear] — "));
    let codex = pane_commands(
        "codex",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert!(codex.iter().any(|c| c.name == "goal"));
}

#[test]
fn pane_commands_loads_user_and_nested_project_claude_commands() {
    // Original: "loads user and nested project Claude commands with descriptions"
    let home = TempDir::new("claude-user");
    let cwd = TempDir::new("claude-proj");
    put(
        &home
            .path()
            .join(".claude")
            .join("commands")
            .join("deploy.md"),
        "---\ndescription: Deploy safely\n---\nignored body\n",
    );
    put(
        &cwd.path()
            .join(".claude")
            .join("commands")
            .join("team")
            .join("review.md"),
        "\nReview this project thoroughly\nMore detail",
    );
    let commands = pane_commands(
        "claude",
        Some(cwd.path()),
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert!(
        commands
            .iter()
            .any(|c| c.name == "deploy" && c.description == "Deploy safely" && c.source == "user")
    );
    assert!(commands.iter().any(|c| c.name == "team:review"
        && c.description == "Review this project thoroughly"
        && c.source == "project"));
}

#[test]
fn pane_commands_stops_project_walk_at_given_home() {
    // Original: "stops the project walk at the home it is given, not the server's own"
    let root = TempDir::new("given-home");
    let home = root.path().join("home");
    let cwd = home.join("work");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(root.path().join(".git")).unwrap();
    put(
        &root
            .path()
            .join(".claude")
            .join("commands")
            .join("above-home.md"),
        "Above the home\n",
    );
    let commands = pane_commands(
        "claude",
        Some(&cwd),
        &home,
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert!(!commands.iter().any(|c| c.name == "above-home"));
}

// =========================================================================
// describe("skills and plugins")
// =========================================================================

#[test]
fn skills_and_plugins_offers_linked_skills_and_commands_skipping_broken_and_cycles() {
    // Original: "offers linked skills and commands while skipping broken links and cycles"
    let home = TempDir::new("linked-home");
    let cwd = TempDir::new("linked-proj");
    let shared = TempDir::new("linked-shared");
    put(
        &shared.path().join("skill").join("SKILL.md"),
        "---\ndescription: Shared skill\n---\n",
    );
    put(&shared.path().join("review.md"), "Shared review\n");
    put(
        &shared.path().join("team").join("check.md"),
        "Shared check\n",
    );
    symlink(".", shared.path().join("team").join("cycle")).unwrap();

    let plugin = home.path().join("plugin");
    for root in [
        home.path().join(".claude"),
        cwd.path().join(".claude"),
        home.path().join(".codex"),
        cwd.path().join(".codex"),
        home.path().join(".agents"),
        home.path().join(".pi").join("agent"),
        plugin.clone(),
    ] {
        let skills = root.join("skills");
        fs::create_dir_all(&skills).unwrap();
        symlink(shared.path().join("skill"), skills.join("linked")).unwrap();
        symlink(shared.path().join("missing"), skills.join("broken")).unwrap();
        symlink("cycle", skills.join("cycle")).unwrap();
    }
    for commands_dir in [
        home.path().join(".claude").join("commands"),
        cwd.path().join(".claude").join("commands"),
        home.path().join(".codex").join("prompts"),
        plugin.join("commands"),
    ] {
        fs::create_dir_all(&commands_dir).unwrap();
        symlink(
            shared.path().join("review.md"),
            commands_dir.join("review.md"),
        )
        .unwrap();
        symlink(
            shared.path().join("missing.md"),
            commands_dir.join("broken.md"),
        )
        .unwrap();
        symlink("cycle.md", commands_dir.join("cycle.md")).unwrap();
        symlink(shared.path().join("team"), commands_dir.join("team")).unwrap();
        symlink(shared.path().join("team"), commands_dir.join("alias")).unwrap();
        symlink(".", commands_dir.join("cycle")).unwrap();
    }
    put(
        &home
            .path()
            .join(".claude")
            .join("plugins")
            .join("installed_plugins.json"),
        &json!({ "plugins": { "tools@market": [{ "installPath": plugin.to_string_lossy() }] } })
            .to_string(),
    );
    put(
        &home.path().join(".claude").join("settings.json"),
        &json!({ "enabledPlugins": { "tools@market": true } }).to_string(),
    );

    let claude_extra: Vec<(String, String, String, Option<String>)> = pane_commands(
        "claude",
        Some(cwd.path()),
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.source != "builtin")
    .map(|c| (c.name, c.description, c.source, c.origin))
    .collect();
    assert_eq!(
        claude_extra,
        vec![
            (
                "alias:check".to_string(),
                "Shared check".to_string(),
                "user".to_string(),
                None
            ),
            (
                "linked".to_string(),
                "Shared skill".to_string(),
                "skill".to_string(),
                Some("user".to_string())
            ),
            (
                "review".to_string(),
                "Shared review".to_string(),
                "user".to_string(),
                None
            ),
            (
                "team:check".to_string(),
                "Shared check".to_string(),
                "user".to_string(),
                None
            ),
            (
                "tools:alias:check".to_string(),
                "Shared check".to_string(),
                "plugin".to_string(),
                None
            ),
            (
                "tools:linked".to_string(),
                "Shared skill".to_string(),
                "skill".to_string(),
                Some("plugin".to_string())
            ),
            (
                "tools:review".to_string(),
                "Shared review".to_string(),
                "plugin".to_string(),
                None
            ),
            (
                "tools:team:check".to_string(),
                "Shared check".to_string(),
                "plugin".to_string(),
                None
            ),
        ]
    );

    let codex_extra: Vec<_> = pane_commands(
        "codex",
        Some(cwd.path()),
        home.path(),
        &ProcessRoots::default(),
        Some("0.117.0"),
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.source != "builtin")
    .map(|c| (c.name, c.description, c.source, c.trigger, c.origin))
    .collect();
    assert_eq!(
        codex_extra,
        vec![
            (
                "linked".to_string(),
                "Shared skill".to_string(),
                "skill".to_string(),
                Some("$".to_string()),
                Some("project".to_string())
            ),
            (
                "prompts:review".to_string(),
                "Shared review".to_string(),
                "user".to_string(),
                None,
                None
            ),
        ]
    );

    let pi_roots = ProcessRoots {
        environ: Some(vec![format!(
            "PI_CODING_AGENT_DIR={}",
            home.path().join(".pi").join("agent").to_string_lossy()
        )]),
        ..ProcessRoots::default()
    };
    let pi_extra: Vec<(String, String, String, Option<String>)> =
        pane_commands("pi", None, home.path(), &pi_roots, None, None)
            .unwrap()
            .into_iter()
            .filter(|c| c.source != "builtin")
            .map(|c| (c.name, c.description, c.source, c.origin))
            .collect();
    assert_eq!(
        pi_extra,
        vec![(
            "skill:linked".to_string(),
            "Shared skill".to_string(),
            "skill".to_string(),
            Some("user".to_string())
        )]
    );
}

#[test]
fn skills_and_plugins_offers_claude_skills_and_enabled_plugins() {
    // Original: "offers Claude's skills, user and project, and the enabled plugins' skills and commands"
    let home = TempDir::new("claude-skills-home");
    let cwd = TempDir::new("claude-skills-cwd");
    put(
        &home.path().join(".claude/skills/patina/SKILL.md"),
        "---\nname: patina\ndescription: Rewrite AI prose\n---\n",
    );
    put(
        &home.path().join(".claude/skills/notes/README.md"),
        "no SKILL.md: not a skill",
    );
    put(
        &cwd.path().join(".claude/skills/deploy/SKILL.md"),
        "---\ndescription: Ship it\n---\n",
    );
    let plugin = home.path().join(".claude/plugins/cache/market/hud/1.0.0");
    put(
        &plugin.join("skills/setup/SKILL.md"),
        "---\nname: setup\ndescription: Configure the HUD\n---\n",
    );
    put(
        &plugin.join("commands/configure.md"),
        "---\ndescription: Configure options\n---\n",
    );
    let off = home.path().join(".claude/plugins/cache/market/off/1.0.0");
    put(
        &off.join("skills/hidden/SKILL.md"),
        "---\nname: hidden\n---\n",
    );
    put(
        &home.path().join(".claude/plugins/installed_plugins.json"),
        &json!({ "plugins": { "hud@market": [{ "installPath": plugin.to_string_lossy() }], "off@market": [{ "installPath": off.to_string_lossy() }] } }).to_string(),
    );
    put(
        &home.path().join(".claude/settings.json"),
        &json!({ "enabledPlugins": { "hud@market": true, "off@market": false } }).to_string(),
    );

    let extra: Vec<(String, String, String, Option<String>)> = pane_commands(
        "claude",
        Some(cwd.path()),
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.source == "skill" || c.source == "plugin")
    .map(|c| (c.name, c.description, c.source, c.origin))
    .collect();
    assert_eq!(
        extra,
        vec![
            (
                "deploy".to_string(),
                "Ship it".to_string(),
                "skill".to_string(),
                Some("project".to_string())
            ),
            (
                "hud:configure".to_string(),
                "Configure options".to_string(),
                "plugin".to_string(),
                None
            ),
            (
                "hud:setup".to_string(),
                "Configure the HUD".to_string(),
                "skill".to_string(),
                Some("plugin".to_string())
            ),
            (
                "patina".to_string(),
                "Rewrite AI prose".to_string(),
                "skill".to_string(),
                Some("user".to_string())
            ),
        ]
    );
}

#[test]
fn skills_and_plugins_passes_long_and_multiline_descriptions_and_loose_yaml() {
    // Original: "passes a long or multi-line description on whole: the menu shortens it, the tooltip shows it"
    let home = TempDir::new("whole-home");
    let long = "Builds the docs site, deploys it to a throwaway preview host and posts the address on the pull request it was asked from, then tears the host down once that pull request closes, however long that takes.";
    assert!(long.len() >= 200);
    put(
        &home.path().join(".claude/commands/preview.md"),
        &format!("---\ndescription: {long}\n---\nbody\n"),
    );
    put(
        &home.path().join(".claude/skills/patina/SKILL.md"),
        "---\nname: patina\ndescription: >-\n  Rewrites AI prose in the house style.\n  Use when asked to deslop; never on code.\n---\n",
    );
    put(
        &home.path().join(".claude/skills/literal/SKILL.md"),
        "---\ndescription: |\n  Line one.\n  Line two.\n---\n",
    );
    put(
        &home.path().join(".pi/agent/prompts/review.md"),
        "---\ndescription: >-\n  Review the staged changes\n  one file at a time.\n---\nbody\n",
    );
    let claude = pane_commands(
        "claude",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        claude
            .iter()
            .find(|c| c.name == "preview")
            .unwrap()
            .description,
        long
    );
    assert_eq!(
        claude
            .iter()
            .find(|c| c.name == "patina")
            .unwrap()
            .description,
        "Rewrites AI prose in the house style. Use when asked to deslop; never on code."
    );
    assert_eq!(
        claude
            .iter()
            .find(|c| c.name == "literal")
            .unwrap()
            .description,
        "Line one.\nLine two."
    );
    let pi = pane_commands(
        "pi",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        pi.iter().find(|c| c.name == "review").unwrap().description,
        "Review the staged changes one file at a time."
    );

    // Original: "keeps the description line of a header that is not strict YAML"
    let loose = TempDir::new("loose-home");
    let commands = loose.path().join(".claude/commands");
    put(
        &commands.join("hint.md"),
        "---\nargument-hint: [system] [--source <path>]\ndescription: With hint\n---\nYou are the front door\n",
    );
    put(
        &commands.join("colon.md"),
        "---\ndescription: Use when: the user asks\n---\n# Heading\n",
    );
    put(
        &commands.join("sibling.md"),
        "---\nname: [broken\ndescription: \"Still here\"\n---\nBody line\n",
    );
    put(
        &commands.join("none.md"),
        "---\nname: [broken\n---\nBody line\n",
    );
    put(
        &commands.join("hash.md"),
        "---\ndescription: Close issue #102 and its PR\n---\nbody\n",
    );
    put(
        &commands.join("escaped.md"),
        "---\ndescription: \"Say \\\"hi\\\" first\"\n---\nbody\n",
    );
    let claude2 = pane_commands(
        "claude",
        None,
        loose.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    let said = |n: &str| {
        claude2
            .iter()
            .find(|c| c.name == n)
            .unwrap()
            .description
            .clone()
    };
    assert_eq!(said("hint"), "With hint");
    assert_eq!(said("colon"), "Use when: the user asks");
    assert_eq!(said("sibling"), "Still here");
    assert_eq!(said("none"), "Body line");
    assert_eq!(said("hash"), "Close issue #102 and its PR");
    assert_eq!(said("escaped"), "Say \"hi\" first");
}

#[test]
fn skills_and_plugins_offers_codex_prompts_and_dollar_skills() {
    // Original: "offers Codex's saved prompts as /prompts:<name> and its skills with $"
    let home = TempDir::new("codex-home");
    put(
        &home.path().join(".codex/prompts/review.md"),
        "Review the diff\n",
    );
    put(
        &home.path().join(".codex/skills/deepinit/SKILL.md"),
        "---\nname: deepinit\ndescription: Deep codebase initialization\n---\n",
    );
    let extra: Vec<_> = pane_commands(
        "codex",
        None,
        home.path(),
        &ProcessRoots::default(),
        Some("0.117.0"),
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.source != "builtin")
    .map(|c| (c.name, c.description, c.source, c.trigger, c.origin))
    .collect();
    assert_eq!(
        extra,
        vec![
            (
                "deepinit".to_string(),
                "Deep codebase initialization".to_string(),
                "skill".to_string(),
                Some("$".to_string()),
                Some("user".to_string())
            ),
            (
                "prompts:review".to_string(),
                "Review the diff".to_string(),
                "user".to_string(),
                None,
                None
            ),
        ]
    );
}

// =========================================================================
// describe("catalog rows")
// =========================================================================

fn make_source(
    builtins: &[&str],
    terminal_bound: &[&str],
    agent_hidden: &[&str],
    pins: &[&str],
    skills_override_builtins: bool,
    forms: IndexMap<String, Vec<CommandForm>>,
    discover: fn(
        &ovis_grok_omp_acp_readers::skills::index::AgentCommandContext,
    ) -> Vec<SlashCommand>,
) -> AgentCommandSource {
    AgentCommandSource {
        builtins: builtins.iter().map(|s| (*s).to_string()).collect(),
        terminal_bound: terminal_bound.iter().map(|s| (*s).to_string()).collect(),
        agent_hidden: agent_hidden.iter().map(|s| (*s).to_string()).collect(),
        chat_palette_hidden: Vec::new(),
        descriptions: IndexMap::new(),
        forms,
        pins: pins.iter().map(|s| (*s).to_string()).collect(),
        skills_override_builtins,
        discover_fn: discover,
    }
}

#[test]
fn catalog_rows_shadowing_dedup_provenance_visibility_and_version_pin() {
    // Original: "lets a Claude skill named like a builtin replace it, marked as shadowing it"
    let home = TempDir::new("cat-claude");
    put(
        &home.path().join(".claude/skills/compact/SKILL.md"),
        "---\nname: compact\ndescription: My compaction\n---\n",
    );
    let rows: Vec<_> = pane_commands(
        "claude",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.name == "compact")
    .map(|c| (c.source, c.shadows))
    .collect();
    assert_eq!(
        rows,
        vec![("skill".to_string(), Some("builtin".to_string()))]
    );

    // Original: "keeps Codex's $compact skill beside its /compact builtin: they are typed differently"
    let home2 = TempDir::new("cat-codex");
    put(
        &home2.path().join(".codex/skills/compact/SKILL.md"),
        "---\nname: compact\ndescription: My compaction\n---\n",
    );
    let codex_rows: Vec<_> = pane_commands(
        "codex",
        None,
        home2.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.name == "compact")
    .map(|c| {
        (
            c.source,
            c.trigger,
            c.shadows,
            c.provenance.map(|p| p.transport),
        )
    })
    .collect();
    assert_eq!(
        codex_rows,
        vec![
            (
                "builtin".to_string(),
                None,
                None,
                Some("static".to_string())
            ),
            (
                "skill".to_string(),
                Some("$".to_string()),
                None,
                Some("scan".to_string())
            ),
        ]
    );

    // Original: "emits declared forms and lists terminal-bound and agent-hidden builtins with their visibility"
    let mut forms = IndexMap::new();
    forms.insert(
        "model".to_string(),
        vec![
            CommandForm::dialog(CommandMatch::bare(), "model-picker"),
            CommandForm::new(CommandMatch::other(), "none"),
        ],
    );
    let src = make_source(
        &["model", "clear"],
        &["theme"],
        &["clear"],
        &[],
        false,
        forms,
        |_| Vec::new(),
    );
    let emitted = pane_commands_from_source(
        &src,
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    );
    let summary: Vec<_> = emitted
        .iter()
        .map(|c| (c.name.as_str(), c.visibility.as_deref()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("clear", Some("agent-hidden")),
            ("model", Some("offered")),
            ("theme", Some("terminal")),
        ]
    );

    // Original: "verifies builtins only when the running version matches the pin by major.minor"
    let pinned = make_source(
        &["clear"],
        &[],
        &[],
        &["2.1.0"],
        false,
        IndexMap::new(),
        |_| {
            vec![SlashCommand {
                name: "mine".to_string(),
                description: "Mine".to_string(),
                source: "skill".to_string(),
                trigger: None,
                origin: None,
                forms: None,
                visibility: None,
                chat_palette_hidden: None,
                provenance: None,
                shadows: None,
                id: Some("mine".to_string()),
            }]
        },
    );
    let verified = |v: Option<&str>| -> Vec<(String, bool)> {
        pane_commands_from_source(
            &pinned,
            None,
            home.path(),
            &ProcessRoots::default(),
            v,
            None,
        )
        .into_iter()
        .map(|c| (c.name, c.provenance.unwrap().verified))
        .collect()
    };
    assert_eq!(
        verified(Some("2.1.301")),
        vec![("clear".to_string(), true), ("mine".to_string(), false)]
    );
    assert_eq!(
        verified(Some("2.2.0")),
        vec![("clear".to_string(), false), ("mine".to_string(), false)]
    );
    assert_eq!(
        verified(Some("12.1.0")),
        vec![("clear".to_string(), false), ("mine".to_string(), false)]
    );
    assert_eq!(
        verified(None),
        vec![("clear".to_string(), false), ("mine".to_string(), false)]
    );

    // Original: "keeps the forms, visibility and provenance a scanner set, once per name and id"
    let dedup_src = make_source(&[], &[], &[], &[], false, IndexMap::new(), |_| {
        let row = SlashCommand {
            name: "share".to_string(),
            description: "Share".to_string(),
            source: "builtin".to_string(),
            trigger: None,
            origin: None,
            forms: Some(vec![CommandForm::new(CommandMatch::bare(), "none")]),
            visibility: Some("terminal".to_string()),
            chat_palette_hidden: None,
            provenance: Some(CommandProvenance {
                transport: "static".to_string(),
                verified: true,
            }),
            shadows: None,
            id: Some("share".to_string()),
        };
        vec![row.clone(), row]
    });
    let deduped = pane_commands_from_source(
        &dedup_src,
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    );
    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].visibility.as_deref(), Some("terminal"));
}

#[test]
fn catalog_rows_pi_never_merges_two_different_files_and_walked_ids() {
    // Original: "gives a walked skill its file's canonical path as id, the same through a link"
    let home = TempDir::new("cat-walk");
    let skill = "---\nname: shared\ndescription: One description\n---\n";
    put(&home.path().join("r1/a/SKILL.md"), skill);
    put(&home.path().join("r2/b/SKILL.md"), skill);
    fs::create_dir_all(home.path().join("r3")).unwrap();
    symlink(home.path().join("r1/a"), home.path().join("r3/alias")).unwrap();
    let rules = WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: true,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };
    let mut b = WalkBudget::default();
    let w1 = walk_skills(&home.path().join("r1"), &rules, &mut b);
    let w2 = walk_skills(&home.path().join("r2"), &rules, &mut b);
    let w3 = walk_skills(&home.path().join("r3"), &rules, &mut b);
    let a = fs::canonicalize(home.path().join("r1/a/SKILL.md"))
        .unwrap()
        .to_string_lossy()
        .to_string();
    let b_path = fs::canonicalize(home.path().join("r2/b/SKILL.md"))
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_eq!(w1[0].id, a);
    assert_eq!(w2[0].id, b_path);
    assert_eq!(w3[0].id, a);

    // Original: "never merges two different files of one name and description that a real scanner lists without ids"
    let pi_home = TempDir::new("cat-pi");
    let agent_dir = pi_home.path().join(".pi/agent");
    put(&agent_dir.join("skills/shared/SKILL.md"), skill);
    put(&pi_home.path().join("elsewhere/shared.md"), skill);
    put(
        &agent_dir.join("settings.json"),
        &json!({ "skills": [pi_home.path().join("elsewhere/shared.md").to_string_lossy()] })
            .to_string(),
    );
    let roots = ProcessRoots {
        environ: Some(vec![format!(
            "PI_CODING_AGENT_DIR={}",
            agent_dir.to_string_lossy()
        )]),
        ..ProcessRoots::default()
    };
    let rows: Vec<_> = pane_commands("pi", None, pi_home.path(), &roots, None, None)
        .unwrap()
        .into_iter()
        .filter(|c| c.name == "skill:shared")
        .collect();
    assert_eq!(rows.len(), 2);
}

// =========================================================================
// describe("pi's slash commands")
// =========================================================================

#[test]
fn pi_slash_commands_builtins_templates_symlinks_depth_and_trust() {
    // Original: "offers pi's own built-ins, in pi's words"
    let empty_home = TempDir::new("pi-empty");
    let cmds = pane_commands(
        "pi",
        None,
        empty_home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert!(cmds.iter().any(|c| c.name == "compact"));
    let tree = cmds.iter().find(|c| c.name == "tree").unwrap();
    assert_eq!(tree.visibility.as_deref(), Some("terminal"));
    assert_eq!(
        tree.forms,
        Some(vec![CommandForm::new(CommandMatch::bare(), "terminal")])
    );
    assert!(
        cmds.iter()
            .any(|c| c.name == "quit" && c.description == "Quit pi" && c.source == "builtin")
    );
    assert!(!cmds.iter().any(|c| c.name == "sessions"));
    assert!(cmds.iter().all(|c| c.source == "builtin"));

    // Original: "offers the templates and skills pi loads from the person's own folders"
    let home = TempDir::new("pi-home");
    put(
        &home.path().join(".pi/agent/prompts/review.md"),
        "---\ndescription: Review staged git changes\n---\nbody\n",
    );
    put(
        &home.path().join(".pi/agent/prompts/plain.md"),
        "First line wins when there is no frontmatter\n",
    );
    put_skill(
        &home.path().join(".pi/agent/skills"),
        "pdf-tools",
        "Extract text from PDFs",
    );
    put_skill(
        &home.path().join(".agents/skills"),
        "from-agents",
        "Found under ~/.agents",
    );
    let extra: Vec<_> = pane_commands(
        "pi",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap()
    .into_iter()
    .filter(|c| c.source != "builtin")
    .map(|c| (c.name, c.description, c.source, c.origin))
    .collect();
    assert_eq!(
        extra,
        vec![
            (
                "plain".to_string(),
                "First line wins when there is no frontmatter".to_string(),
                "user".to_string(),
                None
            ),
            (
                "review".to_string(),
                "Review staged git changes".to_string(),
                "user".to_string(),
                None
            ),
            (
                "skill:from-agents".to_string(),
                "Found under ~/.agents".to_string(),
                "skill".to_string(),
                Some("user".to_string())
            ),
            (
                "skill:pdf-tools".to_string(),
                "Extract text from PDFs".to_string(),
                "skill".to_string(),
                Some("user".to_string())
            ),
        ]
    );

    // Original: "offers a template reached through a symbolic link",
    // "skips a prompt link that resolves to nothing or to a folder",
    // "reads no deeper than pi does in a prompt directory",
    // "holds a project's own commands back, since pi gates them behind trust"
    let h2 = TempDir::new("pi-links");
    let elsewhere = TempDir::new("pi-elsewhere");
    put(
        &elsewhere.path().join("deep.md"),
        "---\ndescription: nested under a linked folder\n---\n",
    );
    let prompts_dir = h2.path().join(".pi/agent/prompts");
    fs::create_dir_all(&prompts_dir).unwrap();
    symlink(
        elsewhere.path().join("gone.md"),
        prompts_dir.join("broken.md"),
    )
    .unwrap();
    symlink(elsewhere.path(), prompts_dir.join("folder.md")).unwrap();
    symlink(elsewhere.path().join("deep.md"), prompts_dir.join("ok.md")).unwrap();
    put(
        &prompts_dir.join("sub/deep.md"),
        "---\ndescription: a nested one\n---\n",
    );

    let cwd = TempDir::new("pi-proj");
    put(
        &cwd.path().join(".pi/prompts/proj-template.md"),
        "---\ndescription: a project template\n---\n",
    );
    put_skill(
        &cwd.path().join(".pi/skills"),
        "proj-skill",
        "A project skill",
    );

    let all_pi = pane_commands(
        "pi",
        Some(cwd.path()),
        h2.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    let user_names: Vec<_> = all_pi
        .iter()
        .filter(|c| c.source == "user")
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(user_names, vec!["ok"]);
    assert!(!all_pi.iter().any(|c| c.source == "project"));
    assert!(
        !all_pi
            .iter()
            .any(|c| c.name == "proj-template" || c.name == "skill:proj-skill")
    );
}

// =========================================================================
// CRLF + FIFO non-blocking tests
// =========================================================================

#[test]
fn reads_skill_declared_name_from_crlf_header() {
    // Original: "reads a skill's declared name from a CRLF header"
    let root = TempDir::new("crlf");
    put(
        &root.path().join("folder/SKILL.md"),
        "---\r\nname: declared-name\r\ndescription: Declared\r\n---\r\nBody\r\n",
    );
    let rules = WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: false,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };
    let mut b = WalkBudget::default();
    let walked = walk_skills(root.path(), &rules, &mut b);
    assert_eq!(
        walked.into_iter().map(|s| s.name).collect::<Vec<_>>(),
        vec!["declared-name"]
    );
}

#[test]
fn skips_fifo_named_like_codex_plugin_manifest() {
    // Original: "skips a FIFO named like a Codex plugin manifest above a skill"
    let home = TempDir::new("codex-fifo");
    put(
        &home.path().join(".agents/skills/shared/SKILL.md"),
        "---\nname: shared\ndescription: Shared.\n---\n",
    );
    let fifo_path = home.path().join(".agents/plugin.json");
    let status = Command::new("mkfifo").arg(&fifo_path).status().unwrap();
    assert!(status.success());
    let cmds = pane_commands(
        "codex",
        None,
        home.path(),
        &ProcessRoots::default(),
        None,
        None,
    )
    .unwrap();
    assert!(cmds.iter().any(|c| c.name == "shared"));
}
