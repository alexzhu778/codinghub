use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

use crate::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandProvenance, CommandSource, CommandTransport, CommandTrigger, CommandVisibility,
    PinVersion, SlashCommand, current_platform,
};
use crate::walk::{
    LooseMarkdown, MAX_WALK_FOLDERS, WalkDepth, WalkRules, ancestors_to_repo_root, description,
    environ_record, join_path, parse_jsonc, path_basename, path_basename_strip, path_dirname,
    read_config_text, read_skill_text, relative_path, walk_skills,
};

pub const MAX_COMMAND_FILES: usize = 1024;

const BUNDLED_DESCRIPTION: &str = "Use ONLY when the user is editing or creating opencode's own configuration: opencode.json, opencode.jsonc, files under .opencode/, or files under ~/.config/opencode/. Also use when creating or fixing opencode agents, subagents, skills, plugins, MCP servers, or permission rules. Do not use for the user's own application code, or for any project that is not configuring opencode itself.";

const V1_PIN: &str = "1.19.3";
const V2_PIN: &str = "2.0.32";

const DESCRIPTIONS_LIST: &[(&str, &str)] = &[
    ("agents", "Switch agent"),
    ("connect", "Connect provider"),
    ("debug", "View debug info"),
    ("diff", "Open diff viewer"),
    ("editor", "Open editor"),
    ("exit", "Exit the app"),
    ("help", "Help"),
    ("init", "guided AGENTS.md setup"),
    ("mcps", "Toggle MCPs"),
    ("models", "Switch model"),
    ("new", "New session"),
    ("redo", "Redo"),
    (
        "review",
        "review changes [commit|branch|pr], defaults to uncommitted",
    ),
    ("sessions", "Switch session"),
    ("skills", "Skills"),
    ("status", "View status"),
    ("themes", "Switch theme"),
    ("undo", "Undo previous message"),
    ("variants", "Switch model variant"),
];

const PICKERS: &[&str] = &[
    "agents", "connect", "editor", "mcps", "models", "sessions", "skills", "themes", "variants",
    "status", "debug", "help", "diff",
];

const V2_TUI_COMMANDS: &[&str] = &[
    "agents",
    "btw",
    "cd",
    "clear",
    "compact",
    "connect",
    "copy",
    "debug",
    "diff",
    "editor",
    "exit",
    "quit",
    "q",
    "export",
    "fork",
    "help",
    "highlights",
    "mcps",
    "models",
    "new",
    "open",
    "projects",
    "project",
    "pair",
    "web",
    "plugins",
    "redo",
    "reload",
    "rename",
    "restart",
    "sessions",
    "resume",
    "continue",
    "settings",
    "skills",
    "stats",
    "status",
    "terminal",
    "themes",
    "timeline",
    "undo",
    "update",
    "usage",
    "variants",
    "thinking",
    "effort",
    "worktrees",
];

pub fn open_code_tui_command(name: &str) -> bool {
    V2_TUI_COMMANDS.contains(&name)
}

struct BuiltinSpec {
    name: &'static str,
    description: &'static str,
    forms: Option<fn() -> Vec<CommandForm>>,
    visibility: Option<CommandVisibility>,
}

fn form_terminal() -> Vec<CommandForm> {
    vec![CommandForm::bare(CommandInteraction::Terminal)]
}

fn form_terminal_other_terminal() -> Vec<CommandForm> {
    vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::Terminal),
    ]
}

fn form_terminal_other_unknown() -> Vec<CommandForm> {
    vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::Unknown),
    ]
}

const V1_BUILTINS: &[BuiltinSpec] = &[
    BuiltinSpec {
        name: "compact",
        description: "Compact session",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "copy",
        description: "Copy session transcript",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "export",
        description: "Export session transcript",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "fork",
        description: "Fork session",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "move",
        description: "Move to another project dir",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "org",
        description: "Switch org",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "rename",
        description: "Rename session",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "thinking",
        description: "Expand or collapse thinking",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "timeline",
        description: "Jump to message",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "timestamps",
        description: "Show or hide timestamps",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "update",
        description: "Update OpenCode",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "warp",
        description: "Change the workspace for the session",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "workspaces",
        description: "Manage workspaces",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
];

const V2_BUILTINS: &[BuiltinSpec] = &[
    BuiltinSpec {
        name: "btw",
        description: "Ask a side question",
        forms: Some(form_terminal_other_terminal),
        visibility: None,
    },
    BuiltinSpec {
        name: "cd",
        description: "Change working directory",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "clear",
        description: "Clear session",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "compact",
        description: "Compact session",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "copy",
        description: "Copy last assistant message",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "export",
        description: "Export session transcript",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "fork",
        description: "Fork session",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "highlights",
        description: "Show release highlights",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "open",
        description: "Open session or project",
        forms: Some(form_terminal),
        visibility: None,
    },
    BuiltinSpec {
        name: "pair",
        description: "Pair device",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "plugins",
        description: "Plugins",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "reload",
        description: "Reload configuration",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "rename",
        description: "Rename session",
        forms: Some(form_terminal_other_unknown),
        visibility: None,
    },
    BuiltinSpec {
        name: "restart",
        description: "Restart service",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "settings",
        description: "Open settings",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "stats",
        description: "Usage statistics",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "terminal",
        description: "New terminal",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "timeline",
        description: "Jump to message",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
    BuiltinSpec {
        name: "update",
        description: "Update OpenCode",
        forms: None,
        visibility: None,
    },
    BuiltinSpec {
        name: "worktrees",
        description: "Manage workspaces",
        forms: Some(form_terminal),
        visibility: Some(CommandVisibility::Terminal),
    },
];

static V1_SKILL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[a-z0-9]+(-[a-z0-9]+)*$").expect("valid V1_SKILL_NAME regex")
});

fn major_minor(version: &str) -> String {
    version.split('.').take(2).collect::<Vec<_>>().join(".")
}

fn is_v2(version: Option<&str>) -> bool {
    let Some(v) = version else {
        return false;
    };
    let bytes = v.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || (i < bytes.len() && bytes[i] != b'.') {
        return false;
    }
    v[..i].parse::<u32>().is_ok_and(|major| major >= 2)
}

fn canonical(path: &str) -> String {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

fn config_commands(path: &str, source: CommandSource, key: &str) -> Vec<SlashCommand> {
    let Ok(text) = read_config_text(Path::new(path), 1024 * 1024) else {
        return Vec::new();
    };
    let Ok(Value::Object(config)) = parse_jsonc(&text) else {
        return Vec::new();
    };
    let Some(Value::Object(commands)) = config.get(key) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, value) in commands {
        let Some(obj) = value.as_object() else {
            continue;
        };
        if !obj.get("template").is_some_and(Value::is_string) {
            continue;
        }
        let desc = obj
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        out.push(SlashCommand::new(name.clone(), desc, source));
    }
    out
}

struct CommandFile {
    name: String,
    path: String,
}

fn command_files(root: &str) -> Vec<CommandFile> {
    let mut files = Vec::new();
    let mut ancestors: HashSet<String> = HashSet::new();
    let mut folders = 0usize;

    fn visit(
        directory: &str,
        root: &Path,
        folders: &mut usize,
        ancestors: &mut HashSet<String>,
        files: &mut Vec<CommandFile>,
    ) {
        *folders += 1;
        if *folders > MAX_WALK_FOLDERS {
            return;
        }
        let real = canonical(directory);
        if !ancestors.insert(real.clone()) {
            return;
        }
        if let Ok(rd) = fs::read_dir(directory) {
            for entry in rd.flatten() {
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                let path = join_path(directory, &entry_name);
                let Ok(target) = fs::metadata(&path) else {
                    continue;
                };
                if files.len() >= MAX_COMMAND_FILES {
                    ancestors.remove(&real);
                    return;
                }
                if target.is_dir() {
                    visit(&path, root, folders, ancestors, files);
                } else if target.is_file() && entry_name.ends_with(".md") {
                    let rel = relative_path(root, Path::new(&path));
                    let name = rel.strip_suffix(".md").unwrap_or(&rel).to_string();
                    files.push(CommandFile { name, path });
                }
            }
        }
        ancestors.remove(&real);
    }

    visit(
        root,
        Path::new(root),
        &mut folders,
        &mut ancestors,
        &mut files,
    );
    files
}

fn build_descriptions() -> BTreeMap<String, String> {
    DESCRIPTIONS_LIST
        .iter()
        .map(|&(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn build_forms() -> BTreeMap<String, Vec<CommandForm>> {
    let mut map = BTreeMap::new();
    for &name in PICKERS {
        map.insert(name.to_string(), form_terminal());
    }
    map.insert(
        "undo".to_string(),
        vec![CommandForm::bare(CommandInteraction::None)],
    );
    map.insert(
        "redo".to_string(),
        vec![CommandForm::bare(CommandInteraction::None)],
    );
    map
}

pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let v2 = is_v2(ctx.version.as_deref());
    let env = environ_record(ctx.env.as_deref());
    let config = env
        .get("OPENCODE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            let xdg = env
                .get("XDG_CONFIG_HOME")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| join_path(&ctx.home, ".config"));
            join_path(&xdg, "opencode")
        });
    let mut projects = ctx
        .cwd
        .as_deref()
        .map(|cwd| ancestors_to_repo_root(cwd, Some(&ctx.home), current_platform()))
        .unwrap_or_default();
    projects.reverse();

    let mut commands: IndexMap<String, SlashCommand> = IndexMap::new();
    let mut directories: Vec<(String, CommandSource)> = Vec::new();
    directories.push((config.clone(), CommandSource::User));
    for directory in &projects {
        directories.push((directory.clone(), CommandSource::Project));
        directories.push((join_path(directory, ".opencode"), CommandSource::Project));
    }

    let mut descriptions: HashMap<String, String> = HashMap::new();
    let json_key = if v2 { "commands" } else { "command" };
    for (directory, src) in &directories {
        for filename in ["opencode.json", "opencode.jsonc"] {
            for cmd in config_commands(&join_path(directory, filename), *src, json_key) {
                commands.insert(cmd.name.clone(), cmd);
            }
        }
        if *src == CommandSource::Project && path_basename(directory) != ".opencode" {
            continue;
        }
        for kind in ["command", "commands"] {
            for CommandFile { name, path } in command_files(&join_path(directory, kind)) {
                let id = canonical(&path);
                let text = if let Some(cached) = descriptions.get(&id) {
                    cached.clone()
                } else {
                    let Ok(raw) = read_skill_text(Path::new(&path), None) else {
                        continue;
                    };
                    let d = description(&raw);
                    descriptions.insert(id.clone(), d.clone());
                    d
                };
                let mut cmd = SlashCommand::new(name.clone(), text, *src);
                cmd.id = Some(id);
                commands.insert(name, cmd);
            }
        }
    }

    let mut skills: IndexMap<String, SlashCommand> = IndexMap::new();
    let mut bundled = SlashCommand::new(
        "customize-opencode",
        BUNDLED_DESCRIPTION,
        CommandSource::Skill,
    );
    bundled.origin = Some(CommandOrigin::Bundled);
    if v2 {
        bundled.trigger = Some(CommandTrigger::At);
    }
    skills.insert("customize-opencode".to_string(), bundled);

    let disabled = |key: &str| -> bool { env.get(key).is_some_and(|v| v == "1" || v == "true") };
    let external = !disabled("OPENCODE_DISABLE_EXTERNAL_SKILLS");
    let claude = external
        && !disabled("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS")
        && !disabled("OPENCODE_DISABLE_CLAUDE_CODE");

    let mut roots: Vec<(String, CommandOrigin)> = Vec::new();
    if external {
        let mut kinds = Vec::new();
        if claude {
            kinds.push(".claude");
        }
        kinds.push(".agents");
        let dirs: Vec<&str> = std::iter::once(ctx.home.as_str())
            .chain(projects.iter().map(String::as_str))
            .collect();
        if v2 {
            for &kind in &kinds {
                for &directory in &dirs {
                    let origin = if directory == ctx.home {
                        CommandOrigin::User
                    } else {
                        CommandOrigin::Project
                    };
                    roots.push((join_path(directory, &format!("{kind}/skills")), origin));
                }
            }
        } else {
            for &directory in &dirs {
                let origin = if directory == ctx.home {
                    CommandOrigin::User
                } else {
                    CommandOrigin::Project
                };
                for &kind in &kinds {
                    roots.push((join_path(directory, &format!("{kind}/skills")), origin));
                }
            }
        }
    }

    let opencode_dirs: Vec<(String, CommandOrigin)> =
        std::iter::once((config.clone(), CommandOrigin::User))
            .chain(
                projects
                    .iter()
                    .map(|d| (join_path(d, ".opencode"), CommandOrigin::Project)),
            )
            .collect();
    let skill_kinds: &[&str] = if v2 {
        &["skills"]
    } else {
        &["skill", "skills"]
    };
    for (directory, origin) in opencode_dirs {
        for &kind in skill_kinds {
            roots.push((join_path(&directory, kind), origin));
        }
    }

    let rules = WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: if v2 {
            LooseMarkdown::Root
        } else {
            LooseMarkdown::None
        },
        ignore_files: false,
        require_description: false,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };

    for (root_path, origin) in roots {
        for skill in walk_skills(Path::new(&root_path), &rules, None) {
            let text = skill.fields.get("description");
            if v2 {
                let id = if path_basename(&skill.path) != "SKILL.md" {
                    path_basename_strip(&skill.path, ".md")
                } else if path_dirname(&skill.path) == root_path {
                    "SKILL".to_string()
                } else {
                    path_basename(&path_dirname(&skill.path))
                };
                let desc = text
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let mut cmd = SlashCommand::new(id.clone(), desc, CommandSource::Skill);
                cmd.trigger = Some(CommandTrigger::At);
                cmd.origin = Some(origin);
                cmd.id = Some(canonical(&skill.path));
                skills.insert(id, cmd);
                continue;
            }
            let Some(name) = skill.fields.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            if name != path_basename(&path_dirname(&skill.path))
                || name.len() > 64
                || !V1_SKILL_NAME_RE.is_match(name)
            {
                continue;
            }
            let desc = match text {
                None => String::new(),
                Some(Value::String(s)) if s.len() <= 1024 => s.trim().to_string(),
                _ => continue,
            };
            let mut cmd = SlashCommand::new(name.to_string(), desc, CommandSource::Skill);
            cmd.origin = Some(origin);
            cmd.id = Some(canonical(&skill.path));
            skills.insert(name.to_string(), cmd);
        }
    }

    let pin = if v2 { V2_PIN } else { V1_PIN };
    let verified = ctx
        .version
        .as_deref()
        .filter(|v| !v.is_empty())
        .is_some_and(|v| major_minor(v) == major_minor(pin));
    let extras: Vec<SlashCommand> = (if v2 { V2_BUILTINS } else { V1_BUILTINS })
        .iter()
        .map(|spec| {
            let mut cmd = SlashCommand::new(spec.name, spec.description, CommandSource::Builtin);
            cmd.visibility = Some(spec.visibility.unwrap_or(CommandVisibility::Offered));
            cmd.forms = Some(
                spec.forms
                    .map(|f| f())
                    .unwrap_or_else(|| vec![CommandForm::bare(CommandInteraction::Unknown)]),
            );
            cmd.provenance = Some(CommandProvenance {
                transport: CommandTransport::Static,
                verified,
            });
            cmd
        })
        .collect();

    let builtin_names: HashSet<String> = DESCRIPTIONS_LIST
        .iter()
        .map(|&(k, _)| k.to_string())
        .chain(extras.iter().map(|r| r.name.clone()))
        .collect();

    let mut out = Vec::new();
    out.extend(extras);
    for (_, cmd) in &commands {
        if !builtin_names.contains(&cmd.name) {
            out.push(cmd.clone());
        }
    }
    for (_, skill) in skills {
        if v2 || (!commands.contains_key(&skill.name) && !builtin_names.contains(&skill.name)) {
            out.push(skill);
        }
    }
    out
}

pub fn source() -> AgentCommandSource {
    AgentCommandSource {
        builtins: DESCRIPTIONS_LIST
            .iter()
            .map(|&(k, _)| k.to_string())
            .collect(),
        descriptions: build_descriptions(),
        forms: build_forms(),
        terminal_bound: [
            "agents", "connect", "editor", "sessions", "skills", "themes",
        ]
        .iter()
        .map(|&s| s.to_string())
        .collect(),
        agent_hidden: Vec::new(),
        chat_palette_hidden: Vec::new(),
        pin: Some(PinVersion::Multiple(&[V1_PIN, V2_PIN])),
        skills_override_builtins: false,
        discover_fn: discover,
    }
}
