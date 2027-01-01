use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandProvenance, CommandShadows, CommandSource, CommandTransport, CommandVisibility,
    PinVersion, SlashCommand, current_platform,
};
use crate::unicode_nfkc::{is_dash_or_minus, is_default_ignorable, nfkc};
use crate::walk::{
    LooseMarkdown, WalkBudget, WalkDepth, WalkRules, ancestors_to_repo_root, bare_other_terminal,
    bare_terminal, bare_terminal_other_none, bare_unknown, create_walk_budget, custom_commands,
    environ_value, form_map, join_path, path_basename, path_dirname, plain_object, read_json_sync,
    resolve_from, walk_skills,
};

pub const TERMINAL_BOUND: &[&str] = &[
    "config",
    "hooks",
    "permissions",
    "plugin",
    "resume",
    "skills",
    "theme",
    "cost",
    "usage",
    "stats",
    "status",
    "help",
    "memory",
    "sandbox",
    "tasks",
    "workflows",
    "powerup",
    "scroll-speed",
    "mobile",
    "passes",
    "add-dir",
    "cd",
    "mcp",
    "artifacts",
    "auto-mode-setup",
    "autofix-pr",
    "bug",
    "chrome",
    "design-login",
    "desktop",
    "feedback",
    "import",
    "install-github-app",
    "install-slack-app",
    "login",
    "logout",
    "privacy-settings",
    "rate-limit-options",
    "remote-control",
    "remote-env",
    "skill-doctor",
    "teleport",
    "terminal-setup",
    "ultrareview",
    "upgrade",
    "usage-credits",
    "web-setup",
    "diff",
    "ide",
    "copy",
    "voice",
    "keybindings",
    "stickers",
    "radio",
];

pub const AGENT_HIDDEN: &[&str] = &["agents", "heapdump", "setup-bedrock", "setup-vertex"];

const REFERENCE: &[&str] = &[
    "add-dir",
    "advisor",
    "agents",
    "artifact-capabilities",
    "artifact-diagramming",
    "artifacts",
    "auto-mode-setup",
    "autocompact",
    "autofix-pr",
    "background",
    "batch",
    "branch",
    "btw",
    "bug",
    "cd",
    "chrome",
    "claude-api",
    "claude-in-chrome",
    "clear",
    "code-review",
    "color",
    "compact",
    "config",
    "context",
    "copy",
    "cost",
    "dataviz",
    "debug",
    "deep-research",
    "design",
    "design-login",
    "design-sync",
    "desktop",
    "diff",
    "doctor",
    "effort",
    "exit",
    "export",
    "fast",
    "feedback",
    "fewer-permission-prompts",
    "focus",
    "fork",
    "goal",
    "heapdump",
    "help",
    "hooks",
    "ide",
    "import",
    "init",
    "insights",
    "install-github-app",
    "install-slack-app",
    "keybindings",
    "list-agents",
    "login",
    "logout",
    "loop",
    "mcp",
    "memory",
    "mobile",
    "model",
    "output-style",
    "passes",
    "permissions",
    "plan",
    "plugin",
    "plugin-authoring",
    "powerup",
    "privacy-settings",
    "radio",
    "rate-limit-options",
    "recap",
    "release-notes",
    "reload-plugins",
    "reload-skills",
    "remote-control",
    "remote-env",
    "rename",
    "resume",
    "review",
    "rewind",
    "run",
    "run-skill-generator",
    "sandbox",
    "schedule",
    "scroll-speed",
    "security-review",
    "setup-bedrock",
    "setup-vertex",
    "simplify",
    "skill-doctor",
    "skills",
    "slides",
    "stats",
    "status",
    "statusline",
    "stickers",
    "stop",
    "subtask",
    "tasks",
    "team-onboarding",
    "teleport",
    "terminal-setup",
    "theme",
    "tui",
    "ultrareview",
    "update-config",
    "upgrade",
    "usage",
    "usage-credits",
    "verify",
    "voice",
    "web-setup",
    "workflow-authoring",
    "workflows",
];

const BUNDLED: &[&str] = &[
    "artifact-capabilities",
    "artifact-diagramming",
    "batch",
    "claude-api",
    "claude-in-chrome",
    "code-review",
    "dataviz",
    "debug",
    "deep-research",
    "design",
    "design-sync",
    "doctor",
    "fewer-permission-prompts",
    "loop",
    "run",
    "run-skill-generator",
    "schedule",
    "simplify",
    "slides",
    "update-config",
    "verify",
    "workflow-authoring",
];

const PIN: &str = "2.1.301";

fn is_bundled(name: &str) -> bool {
    BUNDLED.contains(&name)
}

/// Claude's own commands, without the bundled skills.
pub fn claude_command_names() -> Vec<String> {
    REFERENCE
        .iter()
        .filter(|&&name| !is_bundled(name))
        .map(|&s| s.to_string())
        .collect()
}

fn strip_ignored(s: &str) -> String {
    s.chars()
        .filter(|&c| !c.is_whitespace() && !is_default_ignorable(c))
        .collect()
}

fn fold_case(text: &str) -> String {
    text.split('\u{0131}')
        .map(|part| {
            part.to_uppercase()
                .to_lowercase()
                .replace('\u{03C2}', "\u{03C3}")
        })
        .collect::<Vec<_>>()
        .join("\u{0131}")
}

fn compare_pass(name: &str) -> String {
    let step1 = nfkc(&strip_ignored(name));
    let step2 = fold_case(&step1);
    let step3: String = step2
        .chars()
        .map(|c| if is_dash_or_minus(c) { '-' } else { c })
        .collect();
    let step4 = nfkc(&step3);
    strip_ignored(&step4)
}

pub fn comparable_name(name: &str) -> String {
    let mut key = name.to_string();
    for _ in 0..4 {
        let next = compare_pass(&key);
        if next == key {
            break;
        }
        key = next;
    }
    key
}

fn build_forms() -> BTreeMap<String, Vec<CommandForm>> {
    let mut map = BTreeMap::new();
    map.insert(
        "model".to_string(),
        vec![
            CommandForm::bare_dialog("claude-model"),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map.insert(
        "effort".to_string(),
        vec![
            CommandForm::bare_dialog("claude-effort"),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map.insert(
        "goal".to_string(),
        vec![
            CommandForm::bare_dialog("claude-goal"),
            CommandForm::sub("clear", CommandInteraction::None),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map.insert("btw".to_string(), bare_other_terminal());
    map.insert("rewind".to_string(), bare_terminal());
    map.extend(form_map(
        &["fast", "autocompact", "advisor", "export"],
        &bare_terminal_other_none(),
    ));
    map.insert(
        "plan".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::sub("open", CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ],
    );
    map.insert("code-review".to_string(), bare_unknown());
    map.insert("review".to_string(), bare_unknown());
    map
}

fn build_descriptions() -> BTreeMap<String, String> {
    let pairs: &[(&str, &str)] = &[
        ("add-dir", "Add a new working directory"),
        ("advisor", "Let Claude consult a stronger model"),
        ("artifacts", "Browse published and shared artifacts"),
        ("auto-mode-setup", "Teach auto mode about your environment"),
        (
            "autocompact",
            "Set how full context gets before summarizing",
        ),
        (
            "autofix-pr",
            "Monitor and autofix issues with the current pull request",
        ),
        ("background", "Send this session to the background"),
        ("branch", "Branch the current conversation"),
        (
            "btw",
            "Ask a side question without interrupting the current work",
        ),
        ("bug", "Report a bug or share your conversation"),
        ("cd", "Move this session to a new working directory"),
        ("chrome", "Open Claude in Chrome settings"),
        ("color", "Set the prompt bar color"),
        ("context", "Show current context usage"),
        (
            "doctor",
            "Health-check your Claude Code setup and fix issues",
        ),
        (
            "init",
            "Initialize a new CLAUDE.md file with codebase documentation",
        ),
        (
            "insights",
            "Generate a report analyzing your Claude Code sessions",
        ),
        (
            "security-review",
            "Complete a security review of the pending changes",
        ),
        ("statusline", "Set up Claude Code's status line UI"),
        (
            "team-onboarding",
            "Help teammates ramp on Claude Code with a guide from your usage",
        ),
        ("copy", "Copy a response to the clipboard"),
        ("design-login", "Authorize design-system access"),
        ("export", "Export the conversation to a file or clipboard"),
        ("fast", "Toggle fast mode"),
        ("feedback", "Send feedback or report a bug"),
        ("focus", "Toggle the focused conversation view"),
        ("fork", "Copy this conversation into a background session"),
        ("ide", "Manage IDE integrations"),
        ("import", "Import configuration from another coding agent"),
        ("install-github-app", "Set up Claude GitHub Actions"),
        ("install-slack-app", "Install the Claude Slack app"),
        ("keybindings", "Open keyboard shortcuts"),
        (
            "list-agents",
            "List subagents, teammates and other sessions",
        ),
        ("mcp", "Manage MCP servers"),
        ("mobile", "Show a QR code for the mobile app"),
        ("output-style", "List or switch output styles"),
        ("passes", "Share a free week of Claude Code"),
        ("plan", "Enable plan mode or view the session plan"),
        (
            "powerup",
            "Discover Claude Code features through interactive lessons",
        ),
        ("privacy-settings", "View and update privacy settings"),
        ("radio", "Listen to Claude FM radio"),
        (
            "rate-limit-options",
            "Manage usage limits and upgrade options",
        ),
        ("recap", "Generate a one-line session recap"),
        ("reload-plugins", "Activate pending plugin changes"),
        ("reload-skills", "Reload skills added or changed on disk"),
        (
            "remote-control",
            "Control this session from your phone or browser",
        ),
        ("remote-env", "Choose the default cloud environment"),
        ("rename", "Rename the current conversation"),
        ("rewind", "Restore code or conversation to an earlier point"),
        ("sandbox", "Configure sandboxing"),
        ("skill-doctor", "Show unused skills that cost context"),
        ("stickers", "Order Claude Code stickers"),
        ("subtask", "Send a subagent off with the full context"),
        ("tasks", "View and manage background work"),
        (
            "teleport",
            "Send this session to the cloud or resume a cloud session",
        ),
        ("tui", "Set the terminal UI renderer"),
        (
            "ultrareview",
            "Start a cloud agent that finds and verifies bugs",
        ),
        ("upgrade", "Upgrade your plan"),
        ("usage", "Show session cost, plan usage and activity"),
        ("usage-credits", "Configure or request usage credits"),
        (
            "agents",
            "Print a reminder to ask Claude to manage subagents",
        ),
        (
            "artifact-capabilities",
            "Load the reference for what a published artifact can use",
        ),
        (
            "artifact-diagramming",
            "Load diagramming guidance for artifacts",
        ),
        (
            "batch",
            "Orchestrate large-scale changes across a codebase in parallel",
        ),
        (
            "claude-api",
            "Load Claude API and Managed Agents reference material",
        ),
        (
            "claude-in-chrome",
            "Have Claude carry out a task in your browser",
        ),
        (
            "code-review",
            "Review the current diff or a pull request for bugs",
        ),
        (
            "review",
            "Alias of /code-review: review the current diff or a pull request",
        ),
        ("config", "Open the Settings interface"),
        ("cost", "Alias of /usage"),
        (
            "dataviz",
            "Design guidance for charts, graphs and dashboards",
        ),
        ("debug", "Enable debug logging and troubleshoot issues"),
        (
            "deep-research",
            "Fan out web searches and synthesize a cited report",
        ),
        ("design", "Draft UI mockups and screen flows as artboards"),
        (
            "design-sync",
            "Upload your React design system to Claude Design",
        ),
        (
            "desktop",
            "Continue the session in the Claude Code Desktop app",
        ),
        (
            "fewer-permission-prompts",
            "Add an allowlist for common read-only commands",
        ),
        ("heapdump", "Write a heap snapshot and memory breakdown"),
        ("hooks", "View hook configurations"),
        (
            "loop",
            "Run a prompt repeatedly while the session stays open",
        ),
        ("permissions", "Manage allow, ask and deny rules"),
        ("plugin", "Manage Claude Code plugins"),
        ("plugin-authoring", "Load the reference for writing a mod"),
        ("resume", "Resume a conversation by ID or name"),
        ("run", "Launch and drive your app to see a change working"),
        (
            "run-skill-generator",
            "Teach /run and /verify how to launch your app",
        ),
        ("schedule", "Create, update, list or run routines"),
        ("scroll-speed", "Adjust mouse wheel scroll speed"),
        ("setup-bedrock", "Configure Amazon Bedrock authentication"),
        (
            "setup-vertex",
            "Configure Google Cloud's Agent Platform authentication",
        ),
        (
            "simplify",
            "Review changed code for cleanup and apply fixes",
        ),
        ("skills", "List available skills"),
        ("slides", "Make a presentation as a Claude Slides artifact"),
        ("stats", "Alias of /usage, opened on the Stats tab"),
        ("stop", "Stop the background session you are attached to"),
        ("theme", "Change the color theme"),
        (
            "update-config",
            "Describe a settings change and Claude edits settings.json",
        ),
        ("verify", "Confirm a code change works by running your app"),
        (
            "workflow-authoring",
            "Load the reference for writing workflow scripts",
        ),
        ("voice", "Toggle voice mode"),
        ("web-setup", "Set up cloud sessions with GitHub"),
        ("workflows", "Browse workflows"),
    ];
    pairs
        .iter()
        .map(|&(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn is_off(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(false)) => true,
        Some(Value::Number(n)) => n.as_i64() == Some(0) || n.as_f64() == Some(0.0),
        Some(Value::String(s)) => {
            matches!(
                s.trim().to_lowercase().as_str(),
                "false" | "no" | "off" | "0"
            )
        }
        _ => false,
    }
}

fn canonical(path: &str) -> String {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

fn reserved_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "anthropic-skills" || lower.starts_with("anthropic-skills:")
}

fn not_synced(directory: &str) -> bool {
    directory.eq_ignore_ascii_case("synced")
}

fn claude_skills(
    root: &str,
    origin: CommandOrigin,
    budget: &mut WalkBudget,
    prefix: Option<&str>,
) -> Vec<SlashCommand> {
    let rules = WalkRules {
        depth: WalkDepth::One,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: false,
        skip_names: if origin == CommandOrigin::Plugin {
            None
        } else {
            Some(&not_synced)
        },
        below_skills: false,
        unique_folders: false,
    };
    walk_skills(Path::new(root), &rules, Some(budget))
        .into_iter()
        .filter(|s| !is_off(s.fields.get("user-invocable")))
        .filter(|s| {
            origin == CommandOrigin::Plugin
                || !reserved_name(&path_basename(&path_dirname(&s.path)))
        })
        .map(|s| {
            let name = match prefix {
                Some(p) => format!("{p}:{}", s.name),
                None => s.name,
            };
            let mut cmd = SlashCommand::new(name, s.description, CommandSource::Skill);
            cmd.origin = Some(origin);
            cmd.id = Some(canonical(&s.path));
            cmd
        })
        .collect()
}

fn claude_commands(
    root: &str,
    source: CommandSource,
    budget: &mut WalkBudget,
    prefix: Option<&str>,
) -> Vec<SlashCommand> {
    let include = |fields: &serde_json::Map<String, Value>| !is_off(fields.get("user-invocable"));
    custom_commands(Path::new(root), source, Some(budget), Some(&include), false)
        .into_iter()
        .map(|mut command| {
            let rel = format!("{}.md", command.name.replace(':', "/"));
            let path = join_path(root, &rel);
            command.id = Some(canonical(&path));
            if let Some(p) = prefix {
                command.name = format!("{p}:{}", command.name);
            }
            command
        })
        .collect()
}

fn skill_overrides(config: &str, ancestors: &[String], managed: &str) -> HashMap<String, String> {
    let mut files = Vec::new();
    files.push(join_path(config, "settings.json"));
    for directory in ancestors.iter().rev() {
        files.push(join_path(directory, ".claude/settings.json"));
    }
    for directory in ancestors.iter().rev() {
        files.push(join_path(directory, ".claude/settings.local.json"));
    }
    files.push(join_path(managed, "managed-settings.json"));

    let mut result = HashMap::new();
    for file in files {
        let root_obj = plain_object(read_json_sync(Path::new(&file)).as_ref());
        let overrides = plain_object(root_obj.get("skillOverrides"));
        for (name, state) in overrides {
            if let Value::String(s) = state {
                result.insert(name, s);
            }
        }
    }
    result
}

fn main_checkout(repo: &str) -> Option<String> {
    let content = fs::read_to_string(join_path(repo, ".git")).ok()?;
    let gitdir = content
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:").map(str::trim))?;
    if gitdir.is_empty() {
        return None;
    }
    let directory = resolve_from(repo, gitdir);
    let common = fs::read_to_string(join_path(&directory, "commondir"))
        .ok()?
        .trim()
        .to_string();
    if common.is_empty() {
        None
    } else {
        Some(path_dirname(&resolve_from(&directory, &common)))
    }
}

fn managed_settings_dir(server_env: Option<&HashMap<String, String>>) -> String {
    match current_platform() {
        "darwin" => "/Library/Application Support/ClaudeCode".to_string(),
        "win32" => {
            let pf = server_env
                .and_then(|e| e.get("ProgramFiles"))
                .map(String::as_str)
                .unwrap_or("C:\\Program Files");
            join_path(pf, "ClaudeCode")
        }
        _ => "/etc/claude-code".to_string(),
    }
}

fn plugin_commands(config: &str, budget: &mut WalkBudget) -> Vec<SlashCommand> {
    let settings =
        plain_object(read_json_sync(Path::new(&join_path(config, "settings.json"))).as_ref());
    let enabled = plain_object(settings.get("enabledPlugins"));
    let installed_root = plain_object(
        read_json_sync(Path::new(&join_path(
            config,
            "plugins/installed_plugins.json",
        )))
        .as_ref(),
    );
    let installed = plain_object(installed_root.get("plugins"));
    let mut result = Vec::new();
    for (id, on) in enabled {
        if on != Value::Bool(true) {
            continue;
        }
        let install_path = installed
            .get(&id)
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_object())
            .and_then(|obj| obj.get("installPath"))
            .and_then(|v| v.as_str());
        let Some(install_path) = install_path else {
            continue;
        };
        let plugin = id.split('@').next().unwrap_or(&id);
        result.extend(claude_skills(
            &join_path(install_path, "skills"),
            CommandOrigin::Plugin,
            budget,
            Some(plugin),
        ));
        result.extend(claude_commands(
            &join_path(install_path, "commands"),
            CommandSource::Plugin,
            budget,
            Some(plugin),
        ));
    }
    result
}

pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let mut budget = create_walk_budget();
    let managed = managed_settings_dir(ctx.server_env.as_ref());
    let config = environ_value(ctx.env.as_deref(), "CLAUDE_CONFIG_DIR")
        .unwrap_or_else(|| join_path(&ctx.home, ".claude"));
    let ancestors = ctx
        .cwd
        .as_deref()
        .map(|cwd| ancestors_to_repo_root(cwd, Some(&ctx.home), current_platform()))
        .unwrap_or_default();

    let mut project_skills: Vec<SlashCommand> = ancestors
        .iter()
        .flat_map(|directory| {
            claude_skills(
                &join_path(directory, ".claude/skills"),
                CommandOrigin::Project,
                &mut budget,
                None,
            )
        })
        .collect();
    if let Some(repo) = ancestors.last()
        && project_skills.is_empty()
        && let Some(main) = main_checkout(repo)
    {
        project_skills.extend(claude_skills(
            &join_path(&main, ".claude/skills"),
            CommandOrigin::Project,
            &mut budget,
            None,
        ));
    }

    let overrides = skill_overrides(&config, &ancestors, &managed);
    let visible = |command: &SlashCommand| -> bool {
        !reserved_name(&command.name)
            && overrides.get(&command.name).map(String::as_str) != Some("off")
    };

    let mut candidates: Vec<SlashCommand> = Vec::new();
    candidates.extend(
        claude_skills(
            &join_path(&managed, ".claude/skills"),
            CommandOrigin::User,
            &mut budget,
            None,
        )
        .into_iter()
        .filter(&visible),
    );
    candidates.extend(
        claude_skills(
            &join_path(&config, "skills"),
            CommandOrigin::User,
            &mut budget,
            None,
        )
        .into_iter()
        .filter(&visible),
    );
    candidates.extend(project_skills.into_iter().filter(&visible));
    candidates.extend(
        claude_commands(
            &join_path(&config, "commands"),
            CommandSource::User,
            &mut budget,
            None,
        )
        .into_iter()
        .filter(&visible),
    );
    for directory in &ancestors {
        candidates.extend(
            claude_commands(
                &join_path(directory, ".claude/commands"),
                CommandSource::Project,
                &mut budget,
                None,
            )
            .into_iter()
            .filter(&visible),
        );
    }
    candidates.extend(plugin_commands(&config, &mut budget));

    let local: HashSet<String> = candidates.iter().map(|c| c.name.clone()).collect();
    let mut seen: HashSet<String> = local
        .iter()
        .map(|s| comparable_name(s))
        .chain(REFERENCE.iter().map(|&s| comparable_name(s)))
        .collect();

    for mut command in claude_skills(
        &join_path(&config, "skills/synced"),
        CommandOrigin::User,
        &mut budget,
        None,
    )
    .into_iter()
    .filter(|c| overrides.get(&c.name).map(String::as_str) != Some("off"))
    {
        let comp = comparable_name(&command.name);
        if seen.contains(&comp) {
            command.name = format!("anthropic-skills:{}", command.name);
        }
        seen.insert(comp);
        candidates.push(command);
    }

    let pinned: String = PIN.split('.').take(2).collect::<Vec<_>>().join(".");
    let ver_mm: String = ctx
        .version
        .as_deref()
        .unwrap_or("")
        .split('.')
        .take(2)
        .collect::<Vec<_>>()
        .join(".");
    let verified = ver_mm == pinned;
    let descriptions = build_descriptions();
    let forms = build_forms();

    for &name in BUNDLED {
        if overrides.get(name).map(String::as_str) == Some("off") || local.contains(name) {
            continue;
        }
        let desc = descriptions
            .get(name)
            .cloned()
            .unwrap_or_else(|| format!("Run /{name}"));
        let cmd_forms = forms.get(name).cloned().unwrap_or_else(bare_unknown);
        let mut cmd = SlashCommand::new(name, desc, CommandSource::Builtin);
        cmd.id = Some(name.to_string());
        cmd.forms = Some(cmd_forms);
        cmd.visibility = Some(CommandVisibility::Offered);
        cmd.provenance = Some(CommandProvenance {
            transport: CommandTransport::Static,
            verified,
        });
        candidates.push(cmd);
    }

    let mut unique = HashSet::new();
    candidates
        .into_iter()
        .filter(|c| unique.insert(c.name.clone()))
        .map(|mut command| {
            if command.source != CommandSource::Builtin
                && command.origin != Some(CommandOrigin::Plugin)
                && is_bundled(&command.name)
            {
                command.shadows = Some(CommandShadows::Builtin);
            }
            command
        })
        .collect()
}

pub fn source() -> AgentCommandSource {
    AgentCommandSource {
        builtins: claude_command_names(),
        descriptions: build_descriptions(),
        forms: build_forms(),
        terminal_bound: TERMINAL_BOUND.iter().map(|&s| s.to_string()).collect(),
        agent_hidden: AGENT_HIDDEN.iter().map(|&s| s.to_string()).collect(),
        chat_palette_hidden: Vec::new(),
        pin: Some(PinVersion::Single(PIN)),
        skills_override_builtins: true,
        discover_fn: discover,
    }
}
