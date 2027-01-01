//! Port of `ovis/server/skills/devin.ts`.
//!
//! Discovers Devin CLI builtin commands, native/imported skills, MCP prompts, and plugin skills.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use indexmap::IndexMap;
use ovis_skills_scanner::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandProvenance, CommandShadows, CommandSource, CommandTransport, CommandVisibility,
    PinVersion, ProcessRoots, SlashCommand, current_platform, locale_cmp,
};
use ovis_skills_scanner::walk::{
    LooseMarkdown, WalkDepth, WalkRules, ancestors_to_repo_root, bare_terminal,
    bare_terminal_other_none, bare_terminal_other_unknown, create_walk_budget, custom_commands,
    environ_value, form_map, join_path, path_basename, path_dirname, plain_object,
    read_jsonc_object, relative_path, walk_skills,
};
use serde_json::{Map, Value};

const DESCRIPTIONS_LIST: &[(&str, &str)] = &[
    ("usage", "Show session usage of credits / ACUs"),
    ("context", "Show context window usage"),
    ("mode", "Show or switch mode"),
    ("bug", "Report a bug to the Devin CLI developers"),
    ("handoff", "Hand off between local and Devin cloud"),
    ("accept-edits", "Switch to accept edits mode"),
    ("autonomous", "Switch to autonomous mode"),
    (
        "billing",
        "Choose whether a provider plan pays for its models",
    ),
    (
        "btw",
        "Ask a quick side question without disrupting the conversation",
    ),
    ("bypass", "Switch to bypass mode"),
    ("clear", "Clear conversation history"),
    ("cloud", "Switch this session to run in Devin cloud"),
    (
        "continue",
        "Resume the most recent session or a given session",
    ),
    ("copy", "Copy the last response to clipboard"),
    ("dangerous", "Switch to bypass mode"),
    ("exit", "Exit the application"),
    ("feedback", "Rate the last response"),
    ("fork", "Fork the current session"),
    ("fusion", "Choose a Fusion model"),
    ("help", "Show available commands"),
    ("list-sessions", "List recent sessions"),
    ("login", "Re-authenticate with Devin in this session"),
    ("login-status", "Show login and authentication status"),
    ("logout", "Clear stored credentials and exit"),
    ("normal", "Switch to normal mode"),
    ("org", "Select your Devin organization"),
    ("quit", "Exit the application"),
    ("rename-session", "Rename the current session"),
    ("revert", "Revert back to a previous step"),
    ("rm-session", "Delete a session"),
    ("session-stats", "Show session statistics"),
    ("shortcuts", "Show keyboard shortcuts"),
    ("smart", "Switch to smart mode"),
    ("steps", "List conversation steps"),
    ("title", "Rename the current session"),
    ("update", "Check for and install updates"),
    ("upgrade", "Upgrade your subscription plan"),
    ("yolo", "Switch to bypass mode"),
    ("status", "Check authentication status"),
    ("workspace", "List workspace directories"),
    ("add-dir", "Add an additional workspace directory"),
    ("undo-add-dir", "Remove a workspace directory"),
    ("remove-dir", "Remove a workspace directory"),
    ("ask", "Switch to Ask mode"),
    ("plan", "Switch to Plan mode or plan with a prompt"),
    ("code", "Switch to Code mode or run a prompt"),
    ("compact", "Force conversation compaction"),
    ("fast", "Switch to the fastest available model"),
    ("loop", "Run a prompt then auto-review the diff in a loop"),
    (
        "goal",
        "Set a goal the agent keeps working on until it is done",
    ),
    ("recap", "Recap the session"),
    ("share", "Share this conversation with your team on Devin"),
    ("pickup", "Pick up a Devin session"),
    ("ssh", "Connect to a workspace over SSH"),
    ("bypass-permissions", "Switch to bypass permissions mode"),
    ("models", "Choose a model"),
    ("debug", "Show debugging information"),
    ("workspaces", "List workspaces"),
    ("rename", "Rename the session"),
    ("mcp", "Manage Model Context Protocol servers"),
    ("resume", "Resume a session"),
    ("config", "Open configuration"),
    ("hooks", "Manage hooks"),
    ("theme", "Choose a theme"),
    ("model", "Choose a model"),
    (
        "declarative-repo-setup",
        "Set up repository instructions for Devin",
    ),
    ("upload-secrets", "Upload repository secrets to Devin"),
];

const CHAT_PALETTE_HIDDEN: &[&str] = &[
    "accept-edits",
    "ask",
    "autonomous",
    "bypass",
    "bypass-permissions",
    "code",
    "dangerous",
    "fast",
    "normal",
    "plan",
    "smart",
    "yolo",
];

const TERMINAL_BOUND: &[&str] = &[
    "status",
    "context",
    "session-stats",
    "help",
    "usage",
    "workspaces",
    "recap",
    "steps",
    "model",
    "models",
    "fusion",
    "org",
    "billing",
    "login",
    "login-status",
    "resume",
    "config",
    "hooks",
    "mcp",
    "theme",
    "shortcuts",
    "btw",
    "handoff",
    "logout",
];

fn import_settings(value: Option<&Value>) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    for (k, v) in plain_object(value) {
        if let Some(b) = v.as_bool() {
            map.insert(k, b);
        }
    }
    map
}

fn mcp_prompts(configs: &[Map<String, Value>]) -> Vec<SlashCommand> {
    let mut servers: IndexMap<String, Map<String, Value>> = IndexMap::new();
    for file in configs {
        for (server, raw) in plain_object(file.get("mcpServers")) {
            servers.insert(server, plain_object(Some(&raw)));
        }
    }
    let mut prompts: IndexMap<String, SlashCommand> = IndexMap::new();
    for (server, server_config) in servers {
        if server_config.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(Value::Array(items)) = server_config.get("prompts") else {
            continue;
        };
        for item in items {
            let Some(prompt) = item.as_str() else {
                continue;
            };
            if prompt.is_empty() {
                continue;
            }
            let name = format!("mcp__{server}__{prompt}");
            let mut cmd = SlashCommand::new(
                name.clone(),
                format!("MCP prompt {prompt} from {server}"),
                CommandSource::Plugin,
            );
            cmd.origin = Some(CommandOrigin::Plugin);
            cmd.id = Some(name.clone());
            prompts.insert(name, cmd);
        }
    }
    prompts.into_values().collect()
}

fn read_config(path: &str) -> Map<String, Value> {
    if path.is_empty() {
        return Map::new();
    }
    let p = Path::new(path);
    if p.exists() {
        read_jsonc_object(p, true)
    } else {
        Map::new()
    }
}

fn trigger_allows_user(fields: &Map<String, Value>) -> bool {
    match fields.get("triggers") {
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("user")),
        _ => true,
    }
}

struct DiscoveredEntry {
    namespace: String,
    command: SlashCommand,
}

fn discover_devin(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let mut budget = create_walk_budget();
    let config_home = environ_value(ctx.env.as_deref(), "XDG_CONFIG_HOME")
        .unwrap_or_else(|| join_path(&ctx.home, ".config"));
    let data_home = environ_value(ctx.env.as_deref(), "XDG_DATA_HOME")
        .unwrap_or_else(|| join_path(&ctx.home, ".local/share"));
    let project = ctx.repo_root.as_deref().or(ctx.cwd.as_deref());

    let user_config = read_config(&join_path(&config_home, "devin/config.json"));
    let project_config = match project {
        Some(proj) if !proj.is_empty() => read_config(&join_path(proj, ".devin/config.json")),
        _ => Map::new(),
    };

    let mut user_imports: HashMap<String, bool> = [
        ("claude".to_string(), true),
        ("windsurf".to_string(), true),
        ("copilot".to_string(), true),
        ("cursor".to_string(), true),
    ]
    .into_iter()
    .collect();
    for (name, enabled) in import_settings(user_config.get("read_config_from")) {
        user_imports.insert(name, enabled);
    }
    let mut project_imports = user_imports.clone();
    for (name, enabled) in import_settings(project_config.get("read_config_from")) {
        if !enabled {
            project_imports.insert(name, false);
        }
    }

    let mut found: Vec<DiscoveredEntry> = Vec::new();
    let add = |found: &mut Vec<DiscoveredEntry>,
               budget: &mut ovis_skills_scanner::walk::WalkBudget,
               root: &str,
               namespace: &str,
               origin: CommandOrigin,
               recursive: bool,
               plugin: bool| {
        let rules = WalkRules {
            depth: if recursive {
                WalkDepth::Recursive
            } else {
                WalkDepth::One
            },
            loose_markdown: LooseMarkdown::None,
            ignore_files: false,
            require_description: false,
            ..Default::default()
        };
        for skill in walk_skills(Path::new(root), &rules, Some(budget)) {
            if !trigger_allows_user(&skill.fields) {
                continue;
            }
            let name = path_basename(&path_dirname(&skill.path));
            let final_name = if plugin {
                format!("{namespace}:{name}")
            } else {
                name
            };
            let mut cmd = SlashCommand::new(final_name, skill.description, CommandSource::Skill);
            cmd.origin = Some(origin);
            cmd.id = skill.id;
            found.push(DiscoveredEntry {
                namespace: namespace.to_string(),
                command: cmd,
            });
        }
    };

    let scopes: [(Option<&str>, CommandOrigin); 2] = [
        (Some(ctx.home.as_str()), CommandOrigin::User),
        (project, CommandOrigin::Project),
    ];
    for (base_opt, origin) in scopes {
        let Some(base) = base_opt.filter(|b| !b.is_empty()) else {
            continue;
        };
        let imports = if origin == CommandOrigin::User {
            &user_imports
        } else {
            &project_imports
        };
        let start = found.len();
        let devin_root = if origin == CommandOrigin::User {
            join_path(&config_home, "devin/skills")
        } else {
            join_path(base, ".devin/skills")
        };
        let cognition_root = if origin == CommandOrigin::User {
            join_path(&config_home, "cognition/skills")
        } else {
            join_path(base, ".cognition/skills")
        };
        add(
            &mut found,
            &mut budget,
            &devin_root,
            "devin",
            origin,
            false,
            false,
        );
        add(
            &mut found,
            &mut budget,
            &cognition_root,
            "cognition",
            origin,
            false,
            false,
        );
        add(
            &mut found,
            &mut budget,
            &join_path(base, ".agents/skills"),
            "agents",
            origin,
            false,
            false,
        );

        let mut seen = HashSet::new();
        let mut index = start;
        while index < found.len() {
            if seen.contains(&found[index].command.name) {
                found.remove(index);
            } else {
                seen.insert(found[index].command.name.clone());
                index += 1;
            }
        }

        if imports.get("windsurf").copied().unwrap_or(false) {
            let root = if origin == CommandOrigin::User {
                join_path(&ctx.home, ".codeium/windsurf/skills")
            } else {
                join_path(base, ".windsurf/skills")
            };
            add(
                &mut found,
                &mut budget,
                &root,
                "windsurf",
                origin,
                false,
                false,
            );
        }
        if imports.get("cursor").copied().unwrap_or(false) {
            let root = if origin == CommandOrigin::User {
                join_path(&ctx.home, ".cursor/skills")
            } else {
                join_path(base, ".cursor/skills")
            };
            add(
                &mut found,
                &mut budget,
                &root,
                "cursor",
                origin,
                true,
                false,
            );
        }
        if imports.get("claude").copied().unwrap_or(false) {
            add(
                &mut found,
                &mut budget,
                &join_path(base, ".claude/skills"),
                "claude",
                origin,
                true,
                false,
            );
            if origin == CommandOrigin::Project {
                let cmd_root = join_path(base, ".claude/commands");
                for mut command in custom_commands(
                    Path::new(&cmd_root),
                    CommandSource::Skill,
                    Some(&mut budget),
                    Some(&trigger_allows_user),
                    false,
                ) {
                    command.origin = Some(origin);
                    found.push(DiscoveredEntry {
                        namespace: "claude".to_string(),
                        command,
                    });
                }
            }
        }
        if imports.get("copilot").copied().unwrap_or(false) {
            let root = if origin == CommandOrigin::User {
                let copilot_home = environ_value(ctx.env.as_deref(), "COPILOT_HOME")
                    .unwrap_or_else(|| join_path(&ctx.home, ".copilot"));
                join_path(&copilot_home, "skills")
            } else {
                join_path(base, ".github/skills")
            };
            add(
                &mut found,
                &mut budget,
                &root,
                "copilot",
                origin,
                true,
                false,
            );
        }
    }

    let mut mcp_configs = vec![
        user_config,
        project_config,
        read_config(&join_path(&config_home, "devin/mcp_config.json")),
    ];
    if let Some(proj) = project.filter(|p| !p.is_empty()) {
        mcp_configs.push(read_config(&join_path(proj, ".devin/mcp_config.json")));
        mcp_configs.push(read_config(&join_path(
            proj,
            ".devin/mcp_config.local.json",
        )));
    }
    for command in mcp_prompts(&mcp_configs) {
        found.push(DiscoveredEntry {
            namespace: "devin".to_string(),
            command,
        });
    }

    let plugin_root = join_path(&data_home, "devin/cli/plugins");
    let mut visited: HashSet<String> = HashSet::new();
    walk_plugins(
        Path::new(&plugin_root),
        &mut visited,
        &mut found,
        &mut budget,
    );

    let native: HashSet<&str> = ["devin", "cognition", "agents"].into_iter().collect();
    let native_files: HashSet<String> = found
        .iter()
        .filter(|item| native.contains(item.namespace.as_str()))
        .filter_map(|item| item.command.id.clone())
        .collect();
    let listed: Vec<DiscoveredEntry> = found
        .into_iter()
        .filter(|item| {
            native.contains(item.namespace.as_str())
                || item
                    .command
                    .id
                    .as_ref()
                    .is_none_or(|id| !native_files.contains(id))
        })
        .collect();

    let mut namespaces: HashMap<String, HashSet<String>> = HashMap::new();
    for entry in &listed {
        namespaces
            .entry(entry.command.name.clone())
            .or_default()
            .insert(entry.namespace.clone());
    }

    let mut result: IndexMap<String, SlashCommand> = IndexMap::new();
    for mut entry in listed {
        let collides = namespaces
            .get(&entry.command.name)
            .is_some_and(|set| set.len() > 1);
        if collides {
            entry.command.name = format!("{}:{}", entry.namespace, entry.command.name);
        }
        let name = entry.command.name.clone();
        result.insert(name, entry.command);
    }

    result.into_values().collect()
}

fn walk_plugins(
    directory: &Path,
    visited: &mut HashSet<String>,
    found: &mut Vec<DiscoveredEntry>,
    budget: &mut ovis_skills_scanner::walk::WalkBudget,
) {
    if !directory.exists() {
        return;
    }
    let Ok(canonical) = fs::canonicalize(directory) else {
        return;
    };
    let canonical_str = canonical.to_string_lossy().into_owned();
    if !visited.insert(canonical_str) {
        return;
    }

    let manifest_path = [
        ".devin-plugin/plugin.json",
        ".claude-plugin/plugin.json",
        "plugin.json",
    ]
    .iter()
    .map(|rel| directory.join(rel))
    .find(|p| p.exists());

    if let Some(mpath) = manifest_path {
        let manifest = read_config(&mpath.to_string_lossy());
        let Some(plugin_name) = manifest.get("name").and_then(Value::as_str) else {
            return;
        };
        let roots: Vec<String> = match manifest.get("skills") {
            None => vec!["skills".to_string()],
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect(),
            _ => Vec::new(),
        };
        for root in roots {
            let path = directory.join(&root);
            let rel = relative_path(directory, &path);
            if !rel.split(['/', '\\']).any(|seg| seg == "..") {
                let rules = WalkRules {
                    depth: WalkDepth::One,
                    loose_markdown: LooseMarkdown::None,
                    ignore_files: false,
                    require_description: false,
                    ..Default::default()
                };
                for skill in walk_skills(&path, &rules, Some(budget)) {
                    if !trigger_allows_user(&skill.fields) {
                        continue;
                    }
                    let name = path_basename(&path_dirname(&skill.path));
                    let mut cmd = SlashCommand::new(
                        format!("{plugin_name}:{name}"),
                        skill.description,
                        CommandSource::Skill,
                    );
                    cmd.origin = Some(CommandOrigin::Plugin);
                    cmd.id = skill.id;
                    found.push(DiscoveredEntry {
                        namespace: plugin_name.to_string(),
                        command: cmd,
                    });
                }
            }
        }
        return;
    }

    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for entry in names {
        let path = directory.join(entry);
        if fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            walk_plugins(&path, visited, found, budget);
        }
    }
}

/// Constructs Devin's [`AgentCommandSource`] matching `server/skills/devin.ts`.
#[must_use]
pub fn devin_command_source() -> AgentCommandSource {
    let builtins: Vec<String> = DESCRIPTIONS_LIST
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    let descriptions: BTreeMap<String, String> = DESCRIPTIONS_LIST
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let mut forms = form_map(TERMINAL_BOUND, &bare_terminal());
    forms.insert("mode".to_string(), bare_terminal_other_none());
    forms.insert("revert".to_string(), bare_terminal_other_unknown());
    forms.insert("bug".to_string(), bare_terminal_other_unknown());
    forms.insert(
        "add-dir".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::other(CommandInteraction::Terminal),
        ],
    );

    AgentCommandSource {
        builtins,
        descriptions,
        forms,
        terminal_bound: TERMINAL_BOUND.iter().map(|s| (*s).to_string()).collect(),
        agent_hidden: Vec::new(),
        chat_palette_hidden: CHAT_PALETTE_HIDDEN
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        pin: Some(PinVersion::Single("3000.11.92")),
        skills_override_builtins: false,
        discover_fn: discover_devin,
    }
}

/// Computes the full sorted slash-command catalog for a Devin pane, mirroring `paneCommands("devin", ...)`.
#[must_use]
pub fn devin_pane_commands(
    cwd: Option<&str>,
    home: &str,
    process: ProcessRoots,
    version: Option<&str>,
    server_env: Option<HashMap<String, String>>,
) -> Vec<SlashCommand> {
    let source = devin_command_source();
    let verified = version
        .zip(source.pin.as_ref())
        .is_some_and(|(v, pin)| pin.as_slice().contains(&v));

    let mut builtins: IndexMap<String, SlashCommand> = source
        .builtins
        .iter()
        .map(|name| {
            let description = source
                .descriptions
                .get(name)
                .cloned()
                .unwrap_or_else(|| format!("Run /{name}"));
            let forms = source
                .forms
                .get(name)
                .cloned()
                .unwrap_or_else(|| vec![CommandForm::bare(CommandInteraction::Unknown)]);
            let visibility = if source.agent_hidden.iter().any(|n| n == name) {
                CommandVisibility::AgentHidden
            } else if source.terminal_bound.iter().any(|n| n == name) {
                CommandVisibility::Terminal
            } else {
                CommandVisibility::Offered
            };
            (
                name.clone(),
                SlashCommand {
                    name: name.clone(),
                    description,
                    source: CommandSource::Builtin,
                    trigger: None,
                    origin: None,
                    forms: Some(forms),
                    visibility: Some(visibility),
                    chat_palette_hidden: None,
                    provenance: Some(CommandProvenance {
                        transport: CommandTransport::Static,
                        verified,
                    }),
                    shadows: None,
                    id: None,
                },
            )
        })
        .collect();

    let ancestors = cwd
        .map(|c| ancestors_to_repo_root(c, Some(home), current_platform()))
        .unwrap_or_default();
    let repo_root = ancestors.last().cloned();
    let ctx = AgentCommandContext {
        home: home.to_string(),
        cwd: cwd.map(str::to_string),
        repo_root,
        env: process.environ.clone(),
        roots: process,
        version: version.map(str::to_string),
        server_env,
    };

    let discovered = source.discover(&ctx);
    let mut commands = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    for found in discovered {
        let trigger = found.trigger.map(|t| t.as_str()).unwrap_or("/");
        if let Some(id) = &found.id {
            let key = (trigger.to_string(), found.name.clone(), id.clone());
            if !seen.insert(key) {
                continue;
            }
        }
        let mut command = found;
        if command.forms.is_none() {
            command.forms = Some(vec![CommandForm::bare(CommandInteraction::Unknown)]);
        }
        if command.visibility.is_none() {
            command.visibility = Some(CommandVisibility::Offered);
        }
        if command.provenance.is_none() {
            command.provenance = Some(CommandProvenance {
                transport: CommandTransport::Scan,
                verified: false,
            });
        }
        if trigger == "/"
            && source.skills_override_builtins
            && builtins.shift_remove(&command.name).is_some()
        {
            command.shadows = Some(CommandShadows::Builtin);
        }
        commands.push(command);
    }

    let mut all: Vec<SlashCommand> = builtins
        .into_values()
        .chain(commands)
        .map(|mut cmd| {
            if cmd.source == CommandSource::Builtin
                && source.chat_palette_hidden.iter().any(|n| n == &cmd.name)
            {
                cmd.chat_palette_hidden = Some(true);
            }
            cmd
        })
        .collect();

    all.sort_by(|left, right| {
        locale_cmp(&left.name, &right.name)
            .then_with(|| locale_cmp(left.source.as_str(), right.source.as_str()))
    });
    all
}
