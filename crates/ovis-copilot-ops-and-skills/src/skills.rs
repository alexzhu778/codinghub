//! GitHub Copilot CLI slash commands and skill discovery (1:1 port of `server/skills/copilot.ts`).
//!
//! Reuses [`ovis_skills_scanner::walk`] and [`ovis_skills_scanner::types`] directly.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use indexmap::IndexMap;
use js_blank::{is_js_whitespace, js_trim};
use ovis_skills_scanner::types::{
    AgentCommandContext, AgentCommandSource, CommandOrigin, CommandSource, PinVersion, SlashCommand,
};
use ovis_skills_scanner::walk::{
    LooseMarkdown, WalkDepth, WalkRules, bare_terminal_other_unknown, create_walk_budget,
    environ_value, form_map, is_directory, join_path, path_dirname, read_jsonc_object,
    resolve_from, resolve_path_buf, string_list, walk_skills,
};
use serde_json::Value;

/// Ordered Copilot CLI 1.0.105 builtin command descriptions (exact insertion order from `skills/copilot.ts`).
pub const COPILOT_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "init",
        "Initialize Copilot instructions for this repository",
    ),
    ("agent", "Browse and select agents: /agent [name]"),
    ("skills", "Manage skills for enhanced capabilities"),
    ("mcp", "Manage MCP server configuration"),
    ("plugin", "Manage plugins and plugin marketplaces"),
    (
        "model",
        "Select the AI model for this session (use 'auto' to let Copilot pick automatically)",
    ),
    (
        "delegate",
        "Send this session to GitHub and Copilot will create a PR; use --base to choose the PR target branch",
    ),
    ("fleet", "Enable fleet mode for parallel subagent execution"),
    (
        "autopilot",
        "Toggle autopilot mode, or set an autopilot objective with an optional AI-credit limit (--max-ai-credits)",
    ),
    (
        "tasks",
        "View and manage tasks (subagents and shell commands)",
    ),
    ("ide", "Connect to an IDE workspace"),
    ("diff", "Review the changes made in the current directory"),
    ("pr", "Operate on pull requests for the current branch"),
    ("review", "Run code review agent to analyze changes"),
    (
        "security-review",
        "Analyze staged and unstaged changes for security vulnerabilities.",
    ),
    (
        "rubber-duck",
        "Get an independent critique of your current work from the rubber duck agent",
    ),
    ("lsp", "Manage language server configuration"),
    (
        "terminal-setup",
        "Configure terminal for multiline input support (shift+enter)",
    ),
    ("permissions", "Switch between permission modes"),
    (
        "allow-all",
        "Enable all permissions (tools, paths, and URLs)",
    ),
    (
        "sandbox",
        "Manage sandbox settings, including file path permissions, network permissions, and more",
    ),
    (
        "add-dir",
        "Allow file access to a directory and load its .github skills and agents as trusted configuration",
    ),
    (
        "list-dirs",
        "Display allowed directories and exact session path grants",
    ),
    ("cwd", "Change working directory or show current directory"),
    (
        "reset-allowed-tools",
        "Reset session tool and exact-path approvals",
    ),
    (
        "resume",
        "Switch sessions by local or cloud history ID, task ID, or name",
    ),
    (
        "rename",
        "Rename the current session, or auto-generate a name from conversation",
    ),
    (
        "fork",
        "Fork the current session into a new session, optionally with a name",
    ),
    (
        "worktree",
        "Create a new git worktree from your configured base ref and switch into it",
    ),
    (
        "move",
        "Move your uncommitted changes into a new git worktree and switch into it",
    ),
    (
        "context",
        "Show context window token usage and visualization",
    ),
    ("usage", "Display session usage metrics and statistics"),
    (
        "session",
        "View and manage sessions. Use subcommands for details.",
    ),
    (
        "compact",
        "Summarize conversation history to reduce context window usage. Optionally provide focus instructions.",
    ),
    (
        "share",
        "Open sharing actions for this session, or export with file, html, gist, research, or link",
    ),
    (
        "remote",
        "Share this session: remote control from GitHub web and mobile, or directly with another CLI",
    ),
    ("copy", "Copy the last response to the clipboard"),
    ("undo", "Rewind the last turn and revert file changes"),
    ("rewind", "Rewind the last turn and revert file changes"),
    ("help", "Show help for interactive commands"),
    (
        "changelog",
        "Display changelog for CLI versions. Add 'summarize' to get an AI summary.",
    ),
    ("feedback", "Provide feedback about the CLI"),
    (
        "diagnose",
        "Analyze session logs, including why a permission request needed approval",
    ),
    ("theme", "View or set color mode"),
    ("statusline", "Configure status line items"),
    ("footer", "Configure status line items"),
    ("update", "Update the CLI to the latest version"),
    (
        "version",
        "Display version information and check for updates",
    ),
    (
        "experimental",
        "Show available experimental features, or enable/disable experimental mode",
    ),
    (
        "memory",
        "Show memory status, or enable/disable memory across sessions",
    ),
    ("clear", "Abandon this session and start fresh"),
    ("instructions", "View and toggle custom instruction files"),
    (
        "app",
        "Prefer a visual workspace? Try out the GitHub Copilot desktop app",
    ),
    (
        "ask",
        "Ask a side question or reopen a recently cached answer without adding to history",
    ),
    ("chronicle", "Session history tools and insights"),
    (
        "collect-debug-logs",
        "Collect debug logs to a local .tgz file, share with GitHub after consent, or create a secret GitHub gist",
    ),
    ("computer", "Show or toggle Computer Use"),
    (
        "env",
        "Show loaded environment details (instructions, MCP servers, skills, agents, hooks, plugins, LSPs, extensions)",
    ),
    (
        "exit",
        "Exit the CLI; use 'print' to print the session after exiting alt screen",
    ),
    (
        "keep-alive",
        "Manage keep-alive mode (prevents system sleep).",
    ),
    (
        "limits",
        "View or edit session limits; the AI Credit limit is a soft cap",
    ),
    ("login", "Log in to Copilot"),
    ("logout", "Log out of an OAuth login session"),
    ("new", "Start a new conversation"),
    ("plan", "Create an implementation plan before coding"),
    (
        "refine",
        "Rewrite a rough, stream-of-consciousness prompt into a clear one for review",
    ),
    (
        "research",
        "Run deep research investigation using GitHub search and web sources",
    ),
    (
        "restart",
        "Restart the CLI, restoring supported live sessions in this process",
    ),
    ("search", "Search the conversation timeline (experimental)"),
    (
        "settings",
        "Open the settings UI, show, set, or unset a single value",
    ),
    (
        "subagents",
        "Configure default and per-agent subagent models",
    ),
    ("user", "Manage signed-in accounts"),
    ("vim", "Toggle Vim mode for the input"),
    (
        "voice",
        "Manage voice mode (dictation transcription via Foundry Local)",
    ),
];

/// Builtins in `copilot help commands` that are hidden from Copilot's `/` menu.
pub const COPILOT_AGENT_HIDDEN: &[&str] = &["rewind", "footer", "rubber-duck"];

/// Builtins hidden from the chat palette.
pub const COPILOT_CHAT_PALETTE_HIDDEN: &[&str] = &["allow-all", "autopilot", "plan"];

/// Builtins that open a terminal picker/panel/form/pager when sent bare.
pub const COPILOT_TERMINAL_BARE: &[&str] = &[
    "help",
    "agent",
    "skills",
    "mcp",
    "plugin",
    "model",
    "tasks",
    "ide",
    "diff",
    "permissions",
    "sandbox",
    "resume",
    "session",
    "share",
    "feedback",
    "theme",
    "statusline",
    "footer",
    "instructions",
    "chronicle",
    "limits",
    "search",
    "settings",
    "subagents",
    "voice",
    "login",
    "logout",
    "update",
];

/// Pinned Copilot CLI version for this command source.
pub const COPILOT_SKILLS_PIN: &str = "1.0.105";

fn is_typed_only(name: &str) -> bool {
    COPILOT_DESCRIPTIONS.iter().any(|(k, _)| *k == name)
}

/// The folders Copilot reads project skills from, nearest first: up to the repository root inside a
/// repository; outside one, up to the home folder (included) or the filesystem root (1.0.105).
#[must_use]
pub fn project_folders(cwd: &str, home: &str) -> Vec<String> {
    let mut folders = Vec::new();
    let resolved_home = resolve_path_buf(Path::new(home))
        .to_string_lossy()
        .into_owned();
    let mut directory = resolve_path_buf(Path::new(cwd))
        .to_string_lossy()
        .into_owned();
    loop {
        folders.push(directory.clone());
        let git_path = join_path(&directory, ".git");
        let parent = path_dirname(&directory);
        if Path::new(&git_path).exists() || directory == resolved_home || directory == parent {
            break;
        }
        directory = parent;
    }
    folders
}

/// Discovers Copilot skills across project roots, user roots, and `settings.json` `skillDirectories`.
#[must_use]
pub fn discover_copilot_skills(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let copilot_home = environ_value(ctx.env.as_deref(), "COPILOT_HOME")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| join_path(&ctx.home, ".copilot"));

    let settings = read_jsonc_object(Path::new(&join_path(&copilot_home, "settings.json")), true);
    let disabled: HashSet<String> = string_list(settings.get("disabledSkills"), true)
        .into_iter()
        .collect();

    let cwd_opt = ctx.cwd.as_deref().filter(|s| !s.is_empty());

    let added: Vec<String> = string_list(settings.get("skillDirectories"), true)
        .into_iter()
        .filter_map(|path| {
            if let Some(rest) = path.strip_prefix("~/") {
                Some(join_path(&ctx.home, rest))
            } else if Path::new(&path).is_absolute() {
                Some(path)
            } else {
                cwd_opt.map(|cwd| resolve_from(cwd, &path))
            }
        })
        .collect();

    let mut roots: Vec<(String, CommandOrigin)> = Vec::new();
    if let Some(cwd) = cwd_opt {
        for directory in project_folders(cwd, &ctx.home) {
            for prefix in [".github", ".agents", ".claude"] {
                roots.push((
                    join_path(&join_path(&directory, prefix), "skills"),
                    CommandOrigin::Project,
                ));
            }
        }
    }
    roots.push((join_path(&copilot_home, "skills"), CommandOrigin::User));
    roots.push((
        join_path(&join_path(&ctx.home, ".agents"), "skills"),
        CommandOrigin::User,
    ));
    for path in added {
        roots.push((path, CommandOrigin::User));
    }

    let mut budget = create_walk_budget();
    let mut found: IndexMap<String, Option<SlashCommand>> = IndexMap::new();
    let rules = WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: false,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };

    for (root, origin) in roots {
        if !is_directory(Path::new(&root)) {
            continue;
        }
        for skill in walk_skills(Path::new(&root), &rules, Some(&mut budget)) {
            // A SKILL.md without frontmatter Copilot can read fails to load there.
            if skill.fields.is_empty() {
                continue;
            }
            let named = skill
                .fields
                .get("name")
                .and_then(Value::as_str)
                .map(js_trim)
                .unwrap_or("");
            let name = if !named.is_empty() && !named.chars().any(is_js_whitespace) {
                named.to_string()
            } else {
                skill.name
            };
            if found.contains_key(&name) {
                continue;
            }
            let invocable = match skill.fields.get("user-invocable") {
                Some(Value::Bool(false)) => false,
                Some(Value::String(s)) if s == "false" => false,
                _ => true,
            };
            let listed = invocable && !disabled.contains(&name) && !is_typed_only(&name);
            let entry = if listed {
                let mut cmd =
                    SlashCommand::new(name.clone(), skill.description, CommandSource::Skill);
                cmd.origin = Some(origin);
                cmd.id = skill.id;
                Some(cmd)
            } else {
                None
            };
            found.insert(name, entry);
        }
    }

    found.into_values().flatten().collect()
}

/// Returns the Copilot [`AgentCommandSource`] matching `server/skills/copilot.ts::source`.
#[must_use]
pub fn copilot_command_source() -> AgentCommandSource {
    let builtins: Vec<String> = COPILOT_DESCRIPTIONS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !COPILOT_AGENT_HIDDEN.contains(name))
        .map(str::to_string)
        .collect();

    let descriptions: BTreeMap<String, String> = COPILOT_DESCRIPTIONS
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();

    AgentCommandSource {
        builtins,
        descriptions,
        forms: form_map(COPILOT_TERMINAL_BARE, &bare_terminal_other_unknown()),
        terminal_bound: Vec::new(),
        agent_hidden: COPILOT_AGENT_HIDDEN
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        chat_palette_hidden: COPILOT_CHAT_PALETTE_HIDDEN
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        pin: Some(PinVersion::Single(COPILOT_SKILLS_PIN)),
        skills_override_builtins: false,
        discover_fn: discover_copilot_skills,
    }
}
