use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::toml::parse_toml;
use crate::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandSource, CommandTrigger, PinVersion, SlashCommand, current_platform,
};
use crate::walk::{
    MAX_WALK_FOLDERS, ancestors_to_repo_root, canonical_file, environ_record, environ_value,
    join_path, path_basename, path_dirname, pi_templates, plain_object, read_frontmatter,
    read_skill_text, relative_path,
};

const MAX_SCAN_DEPTH: usize = 6;
const PROMPTS_REMOVED_IN: [u32; 3] = [0, 118, 0];
const MANIFESTS: &[&str] = &[
    "plugin.json",
    ".codex-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".cursor-plugin/plugin.json",
];

fn offers_prompts(version: Option<&str>) -> bool {
    let Some(v) = version else {
        return false;
    };
    let v = v.strip_prefix('v').unwrap_or(v);
    let mut parts_iter = v.split('.');
    let mut nums = [0u32; 3];
    for slot in &mut nums {
        let Some(seg) = parts_iter.next() else {
            return false;
        };
        let digits: String = seg.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return false;
        }
        let Ok(n) = digits.parse::<u32>() else {
            return false;
        };
        *slot = n;
    }
    for (idx, &limit) in PROMPTS_REMOVED_IN.iter().enumerate() {
        if nums[idx] != limit {
            return nums[idx] < limit;
        }
    }
    false
}

/// The machine-wide skills root: `%ProgramData%\OpenAI\Codex\skills` on Windows, `/etc/codex/skills` elsewhere.
pub fn admin_skills_root(
    platform: &str,
    env: Option<&[String]>,
    program_data: Option<&str>,
) -> Option<String> {
    if platform != "win32" {
        return Some("/etc/codex/skills".to_string());
    }
    let rec = environ_record(env);
    let base = rec
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("programdata"))
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
        .or_else(|| program_data.filter(|v| !v.is_empty()))?;
    let trimmed = base.trim_end_matches(['\\', '/']);
    Some(format!("{trimmed}\\OpenAI\\Codex\\skills"))
}

fn manifest_name(root: &str) -> Option<String> {
    for &manifest in MANIFESTS {
        let path = join_path(root, manifest);
        let Ok(text) = read_skill_text(Path::new(&path), None) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let fields = plain_object(Some(&val));
        if manifest == "plugin.json" {
            let ok_schema = fields
                .get("$schema")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.starts_with("https://agent-plugins.org/schemas/"));
            if !ok_schema {
                continue;
            }
        }
        let name = fields
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| path_basename(root));
        return Some(name);
    }
    None
}

struct FoundSkill {
    name: String,
    description: String,
    path: String,
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn scan_skills(root: &str, budget_folders: &mut usize) -> Vec<FoundSkill> {
    let mut found = Vec::new();
    let mut ancestors: HashSet<PathBuf> = HashSet::new();

    fn visit(
        directory: &Path,
        depth: usize,
        budget_folders: &mut usize,
        ancestors: &mut HashSet<PathBuf>,
        found: &mut Vec<FoundSkill>,
    ) {
        if *budget_folders == 0 {
            return;
        }
        *budget_folders -= 1;
        let Ok(real) = fs::canonicalize(directory) else {
            return;
        };
        if !ancestors.insert(real.clone()) {
            return;
        }

        let declared = directory.join("SKILL.md");
        if let Ok(meta) = fs::symlink_metadata(&declared)
            && meta.is_file()
        {
            let fields = read_frontmatter(&declared, None);
            let description = fields
                .as_ref()
                .and_then(|f| f.get("description"))
                .and_then(|v| v.as_str())
                .map(collapse_whitespace)
                .unwrap_or_default();
            let named = fields
                .as_ref()
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .map(collapse_whitespace)
                .unwrap_or_default();
            if !description.is_empty() {
                let dir_name = directory
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                found.push(FoundSkill {
                    name: if named.is_empty() { dir_name } else { named },
                    description,
                    path: declared.to_string_lossy().into_owned(),
                });
            }
        }

        if depth < MAX_SCAN_DEPTH
            && let Ok(rd) = fs::read_dir(directory)
        {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let child = directory.join(&name);
                if fs::metadata(&child).is_ok_and(|m| m.is_dir()) {
                    visit(&child, depth + 1, budget_folders, ancestors, found);
                }
            }
        }

        ancestors.remove(&real);
    }

    visit(
        Path::new(root),
        0,
        budget_folders,
        &mut ancestors,
        &mut found,
    );
    found
}

const BUILTINS: &[&str] = &[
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

const TERMINAL_BOUND: &[&str] = &[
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

const AGENT_HIDDEN: &[&str] = &["apps", "debug-config", "debug-m-drop", "debug-m-update"];

fn build_descriptions() -> BTreeMap<String, String> {
    let pairs: &[(&str, &str)] = &[
        ("model", "Choose what model and reasoning effort to use"),
        ("daybreak", "Turn Daybreak on or off"),
        ("config", "Configure Codex preferences"),
        ("apps", "Manage apps"),
        (
            "debug-config",
            "Show config layers and requirement sources for debugging",
        ),
        ("debug-m-drop", "DO NOT USE"),
        ("debug-m-update", "DO NOT USE"),
        ("setup-default-sandbox", "Set up elevated agent sandbox"),
        ("btw", "Start a side conversation in an ephemeral fork"),
        ("quit", "Exit Codex"),
        (
            "ide",
            "Include current selection, open files, and other context from your IDE",
        ),
        ("keymap", "Remap TUI shortcuts"),
        ("vim", "Toggle Vim mode for the composer"),
        ("experimental", "Toggle experimental features"),
        (
            "approve",
            "Approve one retry of a recent auto-review denial",
        ),
        ("memories", "Configure memory use and generation"),
        (
            "import",
            "Import setup, this project, and recent chats from Claude Code",
        ),
        ("review", "Review my current changes and find issues"),
        ("rename", "Rename the current thread"),
        ("new", "Start a new chat during a conversation"),
        ("archive", "Archive this session"),
        ("delete", "Permanently delete this session"),
        ("fork", "Fork the current chat"),
        (
            "worktree",
            "Start or continue a conversation in a new worktree",
        ),
        (
            "init",
            "Create an AGENTS.md file with instructions for Codex",
        ),
        (
            "compact",
            "Summarize conversation to prevent hitting the context limit",
        ),
        ("recap", "Summarize the current conversation now"),
        ("plan", "Switch to Plan mode"),
        ("goal", "Set or view the goal for a long-running task"),
        ("side", "Start a side conversation in an ephemeral fork"),
        ("copy", "Copy the last response or part of it"),
        ("export", "Export the conversation as markdown"),
        (
            "raw",
            "Toggle raw scrollback mode for copy-friendly terminal selection",
        ),
        ("tui", "Choose the TUI mode for the next launch"),
        ("diff", "Show git diff (including untracked files)"),
        ("mention", "Mention a file"),
        (
            "status",
            "Show current session configuration and token usage",
        ),
        ("daemon", "Manage the local background server"),
        ("warnings", "View retained warnings and diagnostic details"),
        ("cd", "Change the current working directory"),
        ("pwd", "Show the current working directory"),
        ("usage", "View account usage or use a usage limit reset"),
        (
            "title",
            "Configure which items appear in the terminal title",
        ),
        (
            "statusline",
            "Configure which items appear in the status line",
        ),
        ("pets", "Choose or hide the terminal pet"),
        ("logout", "Log out of Codex"),
        ("exit", "Exit Codex"),
        ("feedback", "Send logs to maintainers"),
        ("ps", "List background terminals"),
        ("stop", "Stop all background terminals"),
        ("clear", "Clear the terminal and start a new chat"),
        ("subagents", "Switch between this session's subagents"),
        ("resume", "Resume a saved chat"),
        ("permissions", "Choose what Codex is allowed to do"),
        ("agents", "Open the agent command center"),
        ("hooks", "View and manage lifecycle hooks"),
        (
            "mcp",
            "List MCP tools; use /mcp verbose or /mcp login <name>",
        ),
        ("plugins", "Browse plugins"),
        (
            "skills",
            "Use skills to improve how Codex performs specific tasks",
        ),
        (
            "voice",
            "Start or stop voice; use /voice settings to choose a voice",
        ),
        ("theme", "Choose a syntax highlighting theme"),
    ];
    pairs
        .iter()
        .map(|&(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn build_forms() -> BTreeMap<String, Vec<CommandForm>> {
    let terminal = vec![CommandForm::bare(CommandInteraction::Terminal)];
    let none = vec![CommandForm::bare(CommandInteraction::None)];
    let mut map = BTreeMap::new();
    map.insert(
        "model".to_string(),
        vec![CommandForm::bare_dialog("codex-model")],
    );
    for name in ["status", "diff", "pwd", "ps", "mcp"] {
        map.insert(name.to_string(), terminal.clone());
    }
    for name in ["init", "compact"] {
        map.insert(name.to_string(), none.clone());
    }
    for name in ["review", "rename", "export"] {
        map.insert(
            name.to_string(),
            vec![
                CommandForm::bare(CommandInteraction::Terminal),
                CommandForm::other(CommandInteraction::None),
            ],
        );
    }
    map.insert(
        "goal".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::sub("edit", CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ],
    );
    map
}

pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let codex_home = environ_value(ctx.env.as_deref(), "CODEX_HOME")
        .unwrap_or_else(|| join_path(&ctx.home, ".codex"));

    let config = fs::read_to_string(join_path(&codex_home, "config.toml"))
        .ok()
        .and_then(|text| parse_toml(&text).ok())
        .map(|v| plain_object(Some(&v)))
        .unwrap_or_default();

    let skills_obj = plain_object(config.get("skills"));
    let disabled: HashSet<String> = skills_obj
        .get("config")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let setting = plain_object(Some(entry));
            if setting.get("enabled") == Some(&Value::Bool(false))
                && let Some(path) = setting.get("path").and_then(|v| v.as_str())
            {
                return Some(canonical_file(Path::new(path)));
            }
            None
        })
        .collect();

    let mut result: Vec<SlashCommand> = if offers_prompts(ctx.version.as_deref()) {
        pi_templates(
            Path::new(&join_path(&codex_home, "prompts")),
            CommandSource::User,
        )
        .into_iter()
        .map(|mut cmd| {
            cmd.name = format!("prompts:{}", cmd.name);
            cmd
        })
        .collect()
    } else {
        Vec::new()
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut namespaces: HashMap<String, Option<String>> = HashMap::new();

    fn namespace_at(
        directory: &str,
        namespaces: &mut HashMap<String, Option<String>>,
    ) -> Option<String> {
        if let Some(known) = namespaces.get(directory) {
            return known.clone();
        }
        let parent = path_dirname(directory);
        let found = manifest_name(directory).or_else(|| {
            if parent == directory {
                None
            } else {
                namespace_at(&parent, namespaces)
            }
        });
        namespaces.insert(directory.to_string(), found.clone());
        found
    }

    let mut budget_folders = MAX_WALK_FOLDERS;
    let mut load = |root: &str, origin: CommandOrigin, fallback: Option<&str>| {
        for skill in scan_skills(root, &mut budget_folders) {
            let id = canonical_file(Path::new(&skill.path));
            if disabled.contains(&id) || !seen.insert(id.clone()) {
                continue;
            }
            let ns = namespace_at(&path_dirname(&id), &mut namespaces)
                .or_else(|| fallback.map(str::to_string));
            let name = match ns {
                Some(prefix) => format!("{prefix}:{}", skill.name),
                None => skill.name,
            };
            let mut cmd = SlashCommand::new(name, skill.description, CommandSource::Skill);
            cmd.trigger = Some(CommandTrigger::Dollar);
            cmd.origin = Some(origin);
            cmd.id = Some(id);
            result.push(cmd);
        }
    };

    if let Some(cwd) = ctx.cwd.as_deref() {
        for directory in ancestors_to_repo_root(cwd, Some(&ctx.home), current_platform()) {
            load(
                &join_path(&directory, ".agents/skills"),
                CommandOrigin::Project,
                None,
            );
            load(
                &join_path(&directory, ".codex/skills"),
                CommandOrigin::Project,
                None,
            );
        }
    }
    load(
        &join_path(&ctx.home, ".agents/skills"),
        CommandOrigin::User,
        None,
    );
    load(&join_path(&codex_home, "skills"), CommandOrigin::User, None);
    load(
        &join_path(&codex_home, "skills/.system"),
        CommandOrigin::Bundled,
        None,
    );

    let program_data = ctx
        .server_env
        .as_ref()
        .and_then(|e| e.get("ProgramData"))
        .map(String::as_str);
    if let Some(admin) = admin_skills_root(current_platform(), ctx.env.as_deref(), program_data) {
        load(&admin, CommandOrigin::Bundled, None);
    }

    let cache = join_path(&codex_home, "plugins/cache");
    let plugins = config.get("plugins").map(|v| plain_object(Some(v)));
    let mut ancestors: HashSet<PathBuf> = HashSet::new();
    let mut loaded: HashSet<String> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn visit_cache(
        directory: &Path,
        cache: &Path,
        plugins: Option<&serde_json::Map<String, Value>>,
        ancestors: &mut HashSet<PathBuf>,
        loaded: &mut HashSet<String>,
        load: &mut dyn FnMut(&str, CommandOrigin, Option<&str>),
    ) {
        let Ok(path) = fs::canonicalize(directory) else {
            return;
        };
        if !ancestors.insert(path.clone()) {
            return;
        }
        if let Ok(rd) = fs::read_dir(directory) {
            for entry in rd.flatten() {
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                let child = directory.join(&entry_name);
                if !fs::metadata(&child).is_ok_and(|m| m.is_dir()) {
                    continue;
                }
                if entry_name == "skills" {
                    let canon_child = canonical_file(&child);
                    if !loaded.insert(canon_child) {
                        continue;
                    }
                    let rel = relative_path(cache, directory);
                    let parts: Vec<&str> = rel.split('/').collect();
                    let enabled = match plugins {
                        None => true,
                        Some(map) => map.iter().any(|(key, value)| {
                            let mut split = key.split('@');
                            let plugin = split.next().unwrap_or("");
                            let marketplace = split.next();
                            plain_object(Some(value)).get("enabled") == Some(&Value::Bool(true))
                                && (parts.first().copied() == Some(key.as_str())
                                    || parts.first().copied() == Some(plugin)
                                    || (marketplace.is_some()
                                        && parts.first().copied() == marketplace
                                        && parts.get(1).copied() == Some(plugin)))
                        }),
                    };
                    if enabled {
                        let dir_base = directory
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let fallback = if parts.len() > 2 {
                            parts.get(1).copied().unwrap_or(&dir_base)
                        } else {
                            parts.first().copied().unwrap_or(&dir_base)
                        };
                        load(
                            &child.to_string_lossy(),
                            CommandOrigin::Plugin,
                            Some(fallback),
                        );
                    }
                } else if !entry_name.starts_with('.') {
                    visit_cache(&child, cache, plugins, ancestors, loaded, load);
                }
            }
        }
        ancestors.remove(&path);
    }

    visit_cache(
        Path::new(&cache),
        Path::new(&cache),
        plugins.as_ref(),
        &mut ancestors,
        &mut loaded,
        &mut load,
    );

    result
}

pub fn source() -> AgentCommandSource {
    AgentCommandSource {
        builtins: BUILTINS.iter().map(|&s| s.to_string()).collect(),
        descriptions: build_descriptions(),
        forms: build_forms(),
        terminal_bound: TERMINAL_BOUND.iter().map(|&s| s.to_string()).collect(),
        agent_hidden: AGENT_HIDDEN.iter().map(|&s| s.to_string()).collect(),
        chat_palette_hidden: vec!["plan".to_string()],
        pin: Some(PinVersion::Single("0.163.0")),
        skills_override_builtins: false,
        discover_fn: discover,
    }
}
