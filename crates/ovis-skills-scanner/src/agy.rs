use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandSource, PinVersion, SlashCommand, current_platform,
};
use crate::walk::{
    LooseMarkdown, WalkDepth, WalkRules, ancestors_to_repo_root, join_path, path_basename,
    path_dirname, read_frontmatter, resolve_from, walk_skills,
};

const DESCRIPTIONS_LIST: &[(&str, &str)] = &[
    ("add-dir", "Add a directory to the workspace"),
    ("artifact", "View and review artifacts"),
    (
        "agy-customizations",
        "Guide to the Antigravity Customization System",
    ),
    (
        "antigravity-guide",
        "Guide and reference for Google Antigravity",
    ),
    ("agents", "Open the Agent Manager panel"),
    (
        "btw",
        "Ask a side question without interrupting the current task",
    ),
    ("changelog", "Show release notes and changes"),
    ("compact", "Compact conversation context"),
    ("fork", "Branch the current conversation"),
    ("branch", "Branch the current conversation"),
    ("browser", "Invoke a browser agent for web tasks"),
    ("boost", "Invoke the Boost multi-agent orchestrator"),
    ("config", "Open the Settings Editor"),
    ("credits", "View remaining G1 credits"),
    ("feedback", "Submit feedback about the agent"),
    ("clear", "Clear conversation and start a new one"),
    ("new", "Clear conversation and start a new one"),
    ("codesearch", "Search code in the workspace"),
    ("cs", "Search code in the workspace"),
    ("search", "Search code in the workspace"),
    ("context", "Visualize current context usage"),
    ("diff", "View uncommitted changes and per-turn diffs"),
    ("rewind", "Rewind conversation to a previous message"),
    ("undo", "Rewind conversation to a previous message"),
    ("exit", "Exit the CLI"),
    ("quit", "Exit the CLI"),
    ("help", "Show commands and keybindings"),
    ("open", "Open a file or view opened and edited files"),
    ("goal", "Run until the specified goal is finished"),
    ("grill-me", "Interview me to align on a plan"),
    ("usage", "View model quota usage"),
    ("quota", "View model quota usage"),
    ("fast", "Enable fast mode"),
    ("hooks", "Browse active script hooks"),
    ("keybindings", "Open the Keyboard Shortcut Editor"),
    ("effort", "Set effort level for model usage"),
    (
        "schedule",
        "Run an instruction on a schedule or as a one-time timer",
    ),
    ("title", "Toggle the terminal window title"),
    ("tasks", "View background tasks"),
    ("logout", "Log out"),
    ("learn", "Capture reusable skills or rules from recent work"),
    ("plan", "Plan before executing a task"),
    ("planning", "Enable multi-turn plan generation mode"),
    ("permissions", "Open the tool permissions manager"),
    ("mcp", "Open the Model Context Protocol server manager"),
    ("model", "Choose the preferred reasoning model"),
    ("resume", "Open the conversation picker"),
    ("plugin", "Open the Plugins Manager"),
    ("skills", "Browse loaded local and global Agent Skills"),
    ("voice", "Dictate a prompt using your microphone"),
    ("rename", "Rename the current conversation"),
    ("copy", "Copy a planner response to the clipboard"),
    (
        "teamwork-preview",
        "Invoke a team of agents for a large project",
    ),
    ("switch", "Open the conversation picker"),
    ("conversation", "Open the conversation picker"),
    ("teamwork", "Launch collaborative agent teams"),
    ("record", "Dictate a prompt using your microphone"),
    ("remote-control", "Turn remote control on or off"),
    ("statusline", "Toggle the statusline"),
];

const ALIASES: &[(&str, &str)] = &[
    ("switch", "resume"),
    ("conversation", "resume"),
    ("record", "voice"),
    ("quota", "usage"),
];

const CANONICAL_TERMINAL_BOUND: &[&str] = &[
    "model",
    "resume",
    "config",
    "permissions",
    "agents",
    "hooks",
    "mcp",
    "plugin",
    "skills",
    "voice",
    "effort",
    "keybindings",
    "usage",
    "credits",
    "changelog",
    "artifact",
    "codesearch",
    "cs",
    "search",
    "context",
    "diff",
    "help",
    "tasks",
    "rewind",
    "undo",
    "feedback",
    "logout",
];

const LOADED_BUILTIN_SKILLS: &[&str] = &["agy-customizations", "antigravity-guide"];

fn canonical_name(name: &str) -> &str {
    ALIASES
        .iter()
        .find(|&&(alias, _)| alias == name)
        .map(|&(_, canon)| canon)
        .unwrap_or(name)
}

fn build_terminal_bound_vec() -> Vec<String> {
    let mut set: HashSet<&str> = CANONICAL_TERMINAL_BOUND.iter().copied().collect();
    let mut out: Vec<String> = CANONICAL_TERMINAL_BOUND
        .iter()
        .map(|&s| s.to_string())
        .collect();
    for &(alias, _) in ALIASES {
        if set.contains(canonical_name(alias)) && set.insert(alias) {
            out.push(alias.to_string());
        }
    }
    out
}

fn is_description_key(name: &str) -> bool {
    DESCRIPTIONS_LIST.iter().any(|&(k, _)| k == name)
}

fn build_descriptions() -> BTreeMap<String, String> {
    DESCRIPTIONS_LIST
        .iter()
        .map(|&(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn build_forms() -> BTreeMap<String, Vec<CommandForm>> {
    let terminal_form = vec![CommandForm::bare(CommandInteraction::Terminal)];
    let mut map = BTreeMap::new();
    for &name in CANONICAL_TERMINAL_BOUND {
        map.insert(name.to_string(), terminal_form.clone());
    }
    for &(alias, canon) in ALIASES {
        if let Some(forms) = map.get(canon).cloned() {
            map.insert(alias.to_string(), forms);
        }
    }
    map.insert(
        "open".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::other(CommandInteraction::Terminal),
        ],
    );
    map
}

pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let rules = WalkRules {
        depth: WalkDepth::One,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: true,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };
    let terminal_set: HashSet<String> = build_terminal_bound_vec().into_iter().collect();
    let mut found: IndexMap<String, SlashCommand> = IndexMap::new();

    let mut add = |name: String,
                   desc: String,
                   fields: &Map<String, Value>,
                   origin: CommandOrigin,
                   path: &str| {
        if fields.get("disable-slash-command") == Some(&Value::Bool(true))
            || found.contains_key(&name)
            || (origin == CommandOrigin::Bundled
                && (!LOADED_BUILTIN_SKILLS.contains(&name.as_str()) || is_description_key(&name)))
            || (origin == CommandOrigin::Bundled && terminal_set.contains(&name))
        {
            return;
        }
        let id = fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string());
        let mut cmd = SlashCommand::new(name.clone(), desc, CommandSource::Skill);
        cmd.origin = Some(origin);
        cmd.id = Some(id);
        found.insert(name, cmd);
    };

    type AddFn<'a> = &'a mut dyn FnMut(String, String, &Map<String, Value>, CommandOrigin, &str);
    let scan = |root: &str, origin: CommandOrigin, add_fn: AddFn<'_>| {
        for skill in walk_skills(Path::new(root), &rules, None) {
            add_fn(
                skill.name,
                skill.description,
                &skill.fields,
                origin,
                &skill.path,
            );
        }
    };

    let declared = |directory: &str, origin: CommandOrigin, add_fn: AddFn<'_>| {
        let path = join_path(directory, "skills.json");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(Value::Object(config)) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let Some(Value::Array(entries)) = config.get("entries") else {
            return;
        };
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(entry_path) = obj.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            let root = if let Some(rest) = entry_path.strip_prefix("~/") {
                join_path(&ctx.home, rest)
            } else {
                resolve_from(ctx.repo_root.as_deref().unwrap_or(directory), entry_path)
            };
            let excluded: Vec<Value> = obj
                .get("exclude")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if let Some(Value::Array(include_only)) = obj.get("include_only") {
                for item in include_only {
                    let Some(name) = item.as_str() else {
                        continue;
                    };
                    if excluded.iter().any(|e| e.as_str() == Some(name)) {
                        continue;
                    }
                    let skill_path = join_path(&join_path(&root, name), "SKILL.md");
                    let Some(fields) = read_frontmatter(Path::new(&skill_path), None) else {
                        continue;
                    };
                    let Some(desc) = fields.get("description").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if desc.trim().is_empty() {
                        continue;
                    }
                    let final_name = fields
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| path_basename(name));
                    add_fn(final_name, desc.to_string(), &fields, origin, &skill_path);
                }
            } else {
                for skill in walk_skills(Path::new(&root), &rules, None) {
                    let dir_name = path_basename(&path_dirname(&skill.path));
                    if !excluded
                        .iter()
                        .any(|e| e.as_str() == Some(dir_name.as_str()))
                    {
                        add_fn(
                            skill.name,
                            skill.description,
                            &skill.fields,
                            origin,
                            &skill.path,
                        );
                    }
                }
            }
        }
    };

    let project = ctx
        .cwd
        .as_deref()
        .map(|cwd| ancestors_to_repo_root(cwd, Some(&ctx.home), current_platform()))
        .unwrap_or_default();

    for directory in &project {
        for prefix in [".agents", ".agent", "_agents", "_agent"] {
            scan(
                &join_path(&join_path(directory, prefix), "skills"),
                CommandOrigin::Project,
                &mut add,
            );
        }
    }
    for directory in &project {
        for prefix in [".agents", ".agent", "_agents", "_agent"] {
            declared(
                &join_path(directory, prefix),
                CommandOrigin::Project,
                &mut add,
            );
        }
    }

    let config = join_path(&ctx.home, ".gemini/config");
    scan(&join_path(&config, "skills"), CommandOrigin::User, &mut add);

    let plugins = join_path(&config, "plugins");
    if let Ok(rd) = fs::read_dir(&plugins) {
        for entry in rd.flatten() {
            let plugin = entry.file_name().to_string_lossy().into_owned();
            scan(
                &join_path(&join_path(&plugins, &plugin), "skills"),
                CommandOrigin::Plugin,
                &mut add,
            );
        }
    }

    scan(
        &join_path(&ctx.home, ".gemini/antigravity-cli/builtin/skills"),
        CommandOrigin::Bundled,
        &mut add,
    );
    declared(&config, CommandOrigin::User, &mut add);

    found.into_values().collect()
}

pub fn source() -> AgentCommandSource {
    AgentCommandSource {
        builtins: DESCRIPTIONS_LIST
            .iter()
            .map(|&(k, _)| k.to_string())
            .collect(),
        descriptions: build_descriptions(),
        forms: build_forms(),
        terminal_bound: build_terminal_bound_vec(),
        agent_hidden: Vec::new(),
        chat_palette_hidden: vec!["plan".to_string(), "planning".to_string()],
        pin: Some(PinVersion::Single("1.4.0")),
        skills_override_builtins: false,
        discover_fn: discover,
    }
}
