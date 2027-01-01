//! Grok 1.0.62 command catalog and skill discovery (`server/skills/grok.ts`).

use crate::js_blank::{is_js_blank, js_trim};
use crate::json_order::{JsonValue, parse_json};
use crate::protocol::{CommandForm, SlashCommand};
use crate::skills::index::{AgentCommandContext, AgentCommandSource};
use crate::skills::walk::{
    LooseMarkdown, WalkBudget, WalkDepth, WalkRules, bare_terminal, canonical_file, description,
    environ_value, normalize_path, parse_toml_subset, read_frontmatter, walk_skills,
};
use indexmap::IndexMap;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

struct GrokCommandDef {
    name: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
    terminal: bool,
    hidden: bool,
    release_hidden: bool,
}

const RELEASE_BUILD: bool = true;

const GROK_COMMANDS: &[GrokCommandDef] = &[
    GrokCommandDef {
        name: "tutorial",
        description: "Quick tips to get the most out of Grok Build",
        aliases: &["tour", "onboarding"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "settings",
        description: "Open the settings modal",
        aliases: &["config", "preferences", "prefs"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "dashboard",
        description: "Open the Agent Dashboard",
        aliases: &["agents-dashboard", "sessions"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "workflows",
        description: "Browse installed workflows",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "hooks",
        description: "View hooks",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "plugins",
        description: "View plugins",
        aliases: &["plugin"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "marketplace",
        description: "View marketplace",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "skills",
        description: "View skills",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "btw",
        description: "Ask a side question without interrupting",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "voice",
        description: "Ctrl+Space/F8; Esc/Enter to stop",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "new",
        description: "Start a new session",
        aliases: &["clear"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "effort",
        description: "Set reasoning effort for the current model",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "context-window",
        description: "Set the context window for the current model",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "model",
        description: "Switch the active model",
        aliases: &["m"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "context",
        description: "View context usage",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "compact",
        description: "Compact conversation history",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "fork",
        description: "Branch the current session into a peer agent",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "resume",
        description: "Resume a previous session",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "loop",
        description: "Run a prompt on a recurring interval",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "plan",
        description: "Enter plan mode",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "view-plan",
        description: "View the current plan",
        aliases: &["show-plan", "plan-view"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "remember",
        description: "Save a memory note",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "memory",
        description: "Browse, view, and manage your memories",
        aliases: &["mem"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "flush",
        description: "Save this session's memory to disk now",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "dream",
        description: "Consolidate memory now (merge observations into topics)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "recap",
        description: "Summarize the session so far",
        aliases: &["summarize"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "rewind",
        description: "Rewind to a previous turn",
        aliases: &["undo"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "jump",
        description: "Jump to a turn in the conversation",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "expand",
        description: "Re-print the last collapsed block, fully expanded (minimal mode)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "edit-prompt",
        description: "Open an external editor for an empty prompt; use the command palette to preserve a draft",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "queue",
        description: "List the prompts queued behind the running turn",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "session-info",
        description: "Show session info",
        aliases: &["status", "info"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "share",
        description: "Share this session via URL",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "rename",
        description: "Rename the current session",
        aliases: &["title"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "history",
        description: "Search prompt history",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "transcript",
        description: "View the conversation transcript in your pager ($PAGER)",
        aliases: &["log"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "export",
        description: "Export the current conversation to a file or clipboard",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "copy",
        description: "Copy last response to clipboard or file (/copy [N] [file])",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "find",
        description: "Search the conversation scrollback",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "usage",
        description: "View usage",
        aliases: &["cost"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "tasks",
        description: "List background tasks, subagents, and scheduled tasks",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "mcps",
        description: "Show MCP server status",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "workflow",
        description: "Launch a saved workflow, list runs, or manage a run (pause, resume, stop, save)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "personas",
        description: "Manage personas (create, edit, delete)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "config-agents",
        description: "Manage agent definitions",
        aliases: &["agents"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "theme",
        description: "Switch the color theme",
        aliases: &["t"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "auto",
        description: "Toggle Auto-review (classifier approves safe tools)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "always-approve",
        description: "Toggle always-approve mode (skip all permission prompts)",
        aliases: &["yolo"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "vim-mode",
        description: "Toggle vim-style scrollback keybindings (j/k, h/l, g/G, y/Y, …)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "multiline",
        description: "Toggle multiline input mode (swap Enter and Shift+Enter)",
        aliases: &["ml"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "compact-mode",
        description: "Toggle compact UI (less padding, more content)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "timestamps",
        description: "Toggle message timestamps on/off",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "toggle-mouse-reporting",
        description: "Toggle terminal mouse reporting (native click-drag copy/paste)",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "timeline",
        description: "Toggle the timeline sidebar",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "cd",
        description: "Change the working directory for new agents",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "imagine",
        description: "Generate an image from a text description",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "imagine-video",
        description: "Generate a video from a text description",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "docs",
        description: "Open How-to Guides or online Build docs",
        aliases: &["howto", "guides"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "release-notes",
        description: "View release notes for the current version",
        aliases: &["changelog"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "announcements",
        description: "Show or hide announcements",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "feedback",
        description: "Send feedback about the current session",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "privacy",
        description: "Open coding data, retention, and training settings",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "doctor",
        description: "Check this session and show available fixes",
        aliases: &["terminal-setup", "terminal-check", "terminal-info"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "import-claude",
        description: "Open the Claude settings import modal",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "login",
        description: "Log in or re-authenticate with your account",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "logout",
        description: "Log out and return to the login screen",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "home",
        description: "Return to the welcome screen",
        aliases: &["welcome"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "delete",
        description: "Delete this session",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "help",
        description: "Browse commands and keyboard shortcuts",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "quit",
        description: "Quit the application",
        aliases: &["exit"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "gboom",
        description: "Hidden easter egg",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "debug",
        description: "Toggle debug overlays",
        aliases: &[],
        terminal: false,
        hidden: false,
        release_hidden: true,
    },
    GrokCommandDef {
        name: "minimal",
        description: "Switch this session to minimal (scrollback-native) mode, back with /fullscreen",
        aliases: &[],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "fullscreen",
        description: "Switch this session to fullscreen mode, back with /minimal",
        aliases: &["full"],
        terminal: true,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "hooks-trust",
        description: "Trust this project for hook execution",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "hooks-list",
        description: "Show hooks loaded in this session",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "hooks-add",
        description: "Add a custom hook file or directory",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "hooks-remove",
        description: "Remove a custom hook file or directory path",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "hooks-untrust",
        description: "Remove trust for the current project",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "reload-plugins",
        description: "Reload plugins from disk (alias for /plugins reload)",
        aliases: &[],
        terminal: false,
        hidden: true,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "deep-research",
        description: "Research with bounded parallel agents, cross-check evidence, and write a cited report",
        aliases: &[],
        terminal: false,
        hidden: false,
        release_hidden: false,
    },
    GrokCommandDef {
        name: "goal",
        description: "Set, manage, or check an autonomous goal",
        aliases: &[],
        terminal: false,
        hidden: false,
        release_hidden: false,
    },
];

fn grok_descriptions() -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for cmd in GROK_COMMANDS {
        map.insert(cmd.name.to_string(), cmd.description.to_string());
        for alias in cmd.aliases {
            map.insert((*alias).to_string(), cmd.description.to_string());
        }
    }
    map
}

fn absolute(path: Option<&str>, home: &Path) -> Option<PathBuf> {
    let p = path?;
    if p == "~" {
        return Some(home.to_path_buf());
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return Some(home.join(rest));
    }
    if p.starts_with('/') {
        return Some(normalize_path(Path::new(p)));
    }
    None
}

fn skills_table(config_dir: &Path, home: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Ok(content) = fs::read_to_string(config_dir.join("config.toml")) else {
        return (Vec::new(), Vec::new());
    };
    let Some(parsed) = parse_toml_subset(&content) else {
        return (Vec::new(), Vec::new());
    };
    let Some(table) = parsed.get("skills").and_then(JsonValue::as_object) else {
        return (Vec::new(), Vec::new());
    };
    let list = |key: &str| -> Vec<PathBuf> {
        table
            .get(key)
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| absolute(v.as_str(), home))
                    .collect()
            })
            .unwrap_or_default()
    };
    (list("paths"), list("ignore"))
}

struct Root {
    path: PathBuf,
    origin: &'static str,
    scope: String,
    commands: bool,
}

fn plugin_roots(root: &Path, installed: bool) -> Vec<Root> {
    let mut result = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = root.join(&name);
            if fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                result.push(Root {
                    path: path.join("skills"),
                    origin: "plugin",
                    scope: name,
                    commands: false,
                });
            }
        }
    }
    if installed
        && let Ok(text) = fs::read_to_string(root.join("installed_plugins.json"))
        && let Ok(val) = parse_json(&text)
        && let Some(plugins) = val.get("plugins").and_then(JsonValue::as_object)
    {
        for (name, versions_val) in plugins {
            if let Some(versions) = versions_val.as_array() {
                for version in versions {
                    if let Some(install_path) =
                        version.get("installPath").and_then(JsonValue::as_str)
                    {
                        let scope = name.split('@').next().unwrap_or(name).to_string();
                        result.push(Root {
                            path: Path::new(install_path).join("skills"),
                            origin: "plugin",
                            scope,
                            commands: false,
                        });
                    }
                }
            }
        }
    }
    result
}

fn legacy_commands(root: &Path, origin: &str) -> Vec<SlashCommand> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(stem) = name.strip_suffix(".md") else {
            continue;
        };
        let path = root.join(&name);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let trimmed = js_trim(&content);
        let first_line = trimmed
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .find(|l| !is_js_blank(l))
            .unwrap_or("")
            .to_string();
        let source = match origin {
            "plugin" => "plugin",
            "user" => "user",
            _ => "project",
        };
        out.push(SlashCommand {
            name: stem.to_string(),
            description: first_line,
            source: source.to_string(),
            trigger: None,
            origin: Some(origin.to_string()),
            forms: None,
            visibility: None,
            chat_palette_hidden: None,
            provenance: None,
            shadows: None,
            id: Some(canonical_file(&path)),
        });
    }
    out
}

/// Discovers Grok skills, legacy `.md` commands, and plugin skills (`server/skills/grok.ts`).
#[must_use]
pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let home = &ctx.home;
    let grok_home = absolute(environ_value(ctx.env.as_deref(), "GROK_HOME"), home)
        .unwrap_or_else(|| home.join(".grok"));
    let cursor_enabled =
        environ_value(ctx.env.as_deref(), "GROK_CURSOR_SKILLS_ENABLED") != Some("false");
    let claude_enabled =
        environ_value(ctx.env.as_deref(), "GROK_CLAUDE_SKILLS_ENABLED") != Some("false");
    let (paths, ignore) = skills_table(&grok_home, home);

    let mut tiers: Vec<PathBuf> = Vec::new();
    let mut seen_tiers: HashSet<PathBuf> = HashSet::new();
    if let Some(ref cwd) = ctx.cwd {
        let repo = normalize_path(ctx.repo_root.as_deref().unwrap_or(cwd.as_path()));
        let mut directory = normalize_path(cwd);
        loop {
            if seen_tiers.insert(directory.clone()) {
                tiers.push(directory.clone());
            }
            let Some(parent) = directory.parent().map(Path::to_path_buf) else {
                break;
            };
            if directory == repo || parent == directory {
                break;
            }
            directory = parent;
        }
    }

    let mut roots: Vec<Root> = Vec::new();
    let mut add = |path: PathBuf, scope: &str, origin: &'static str, commands: bool| {
        roots.push(Root {
            path,
            origin,
            scope: scope.to_string(),
            commands,
        });
    };

    let resolved_repo = ctx.repo_root.as_deref().map(normalize_path);
    for (index, directory) in tiers.iter().enumerate() {
        let local = index == 0;
        let is_repo = resolved_repo.as_ref().is_some_and(|r| r == directory);
        let scope = if local {
            "local"
        } else if is_repo {
            "repo"
        } else {
            "local"
        };
        add(
            directory.join(".grok").join("skills"),
            scope,
            "project",
            false,
        );
        add(
            directory.join(".grok").join("commands"),
            scope,
            "project",
            true,
        );
        add(
            directory.join(".agents").join("skills"),
            scope,
            "project",
            false,
        );
        add(
            directory.join(".agents").join("commands"),
            scope,
            "project",
            true,
        );
        if claude_enabled {
            add(
                directory.join(".claude").join("skills"),
                scope,
                "project",
                false,
            );
            add(
                directory.join(".claude").join("commands"),
                scope,
                "project",
                true,
            );
        }
        if cursor_enabled {
            add(
                directory.join(".cursor").join("skills"),
                scope,
                "project",
                false,
            );
        }
    }

    add(grok_home.join("skills"), "user", "user", false);
    add(grok_home.join("commands"), "user", "user", true);
    if claude_enabled {
        add(home.join(".claude").join("skills"), "user", "user", false);
        add(home.join(".claude").join("commands"), "user", "user", true);
    }
    if cursor_enabled {
        add(home.join(".cursor").join("skills"), "user", "user", false);
    }
    add(home.join(".agents").join("skills"), "user", "user", false);
    add(home.join(".agents").join("commands"), "user", "user", true);
    for p in paths {
        add(p, "user", "user", false);
    }
    add(
        grok_home.join("bundled").join("skills"),
        "bundled",
        "bundled",
        false,
    );

    for directory in &tiers {
        roots.extend(plugin_roots(
            &directory.join(".grok").join("plugins"),
            false,
        ));
        roots.extend(plugin_roots(
            &directory.join(".claude").join("plugins"),
            false,
        ));
    }
    roots.extend(plugin_roots(&grok_home.join("plugins"), false));
    roots.extend(plugin_roots(&home.join(".claude").join("plugins"), true));

    struct Candidate {
        key: String,
        scope: String,
        row: SlashCommand,
    }
    let mut candidates: Vec<Candidate> = Vec::new();

    for root in roots {
        if root.commands {
            let norm_root = normalize_path(&root.path);
            for cmd in legacy_commands(&root.path, root.origin) {
                if !ignore.iter().any(|p| normalize_path(p) == norm_root) {
                    candidates.push(Candidate {
                        key: cmd.name.clone(),
                        scope: root.scope.clone(),
                        row: cmd,
                    });
                }
            }
            continue;
        }
        let root_is_file = fs::metadata(&root.path).is_ok_and(|m| m.is_file());
        let skills = if root_is_file {
            if let Some(fields) = read_frontmatter(&root.path, None)
                && fields
                    .get("description")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| !is_js_blank(d))
                && let Ok(text) = fs::read_to_string(&root.path)
            {
                let name = fields
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .filter(|n| !is_js_blank(n))
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        root.path
                            .parent()
                            .and_then(Path::file_name)
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_string()
                    });
                vec![crate::skills::walk::WalkedSkill {
                    name,
                    description: description(&text),
                    path: root.path.clone(),
                    fields,
                    id: canonical_file(&root.path),
                }]
            } else {
                Vec::new()
            }
        } else {
            let mut budget = WalkBudget::default();
            let rules = WalkRules {
                depth: WalkDepth::Recursive,
                loose_markdown: LooseMarkdown::None,
                ignore_files: false,
                require_description: true,
                skip_names: None,
                below_skills: false,
                unique_folders: false,
            };
            walk_skills(&root.path, &rules, &mut budget)
        };

        for skill in skills {
            if skill
                .fields
                .get("user-invocable")
                .and_then(JsonValue::as_bool)
                == Some(false)
            {
                continue;
            }
            let dir = skill.path.parent().unwrap_or(Path::new(""));
            if ignore.iter().any(|ig| dir == ig || dir.starts_with(ig)) {
                continue;
            }
            candidates.push(Candidate {
                key: skill.name.clone(),
                scope: root.scope.clone(),
                row: SlashCommand {
                    name: skill.name,
                    description: skill.description,
                    source: "skill".to_string(),
                    trigger: None,
                    origin: Some(root.origin.to_string()),
                    forms: None,
                    visibility: None,
                    chat_palette_hidden: None,
                    provenance: None,
                    shadows: None,
                    id: Some(skill.id),
                },
            });
        }
    }

    let descs = grok_descriptions();
    let mut grouped: IndexMap<String, Vec<Candidate>> = IndexMap::new();
    for cand in candidates {
        grouped.entry(cand.key.clone()).or_default().push(cand);
    }

    let mut result = Vec::new();
    for (key, rows) in grouped {
        let overridden = rows
            .iter()
            .any(|c| c.scope != "bundled" && c.row.origin.as_deref() != Some("plugin"));
        let mut scopes: IndexMap<String, Candidate> = IndexMap::new();
        for cand in rows {
            if !(scopes.contains_key(&cand.scope) || (overridden && cand.scope == "bundled")) {
                scopes.insert(cand.scope.clone(), cand);
            }
        }
        let native_count = scopes
            .values()
            .filter(|c| c.row.origin.as_deref() != Some("plugin"))
            .count();
        let collision = native_count > 1 || descs.contains_key(&key);
        for (scope, mut cand) in scopes {
            if collision || cand.row.origin.as_deref() == Some("plugin") {
                cand.row.name = format!("{scope}:{key}");
            } else {
                cand.row.name.clone_from(&key);
            }
            result.push(cand.row);
        }
    }
    result
}

/// Builds the Grok [`AgentCommandSource`].
#[must_use]
pub fn source() -> AgentCommandSource {
    let descriptions = grok_descriptions();
    let builtins: Vec<String> = descriptions.keys().cloned().collect();
    let mut terminal_bound = Vec::new();
    let mut forms: IndexMap<String, Vec<CommandForm>> = IndexMap::new();
    for cmd in GROK_COMMANDS {
        if cmd.terminal {
            terminal_bound.push(cmd.name.to_string());
            forms.insert(cmd.name.to_string(), bare_terminal());
            for alias in cmd.aliases {
                terminal_bound.push((*alias).to_string());
                forms.insert((*alias).to_string(), bare_terminal());
            }
        }
    }
    let agent_hidden: Vec<String> = GROK_COMMANDS
        .iter()
        .filter(|cmd| cmd.hidden || (RELEASE_BUILD && cmd.release_hidden))
        .map(|cmd| cmd.name.to_string())
        .collect();

    AgentCommandSource {
        builtins,
        descriptions,
        forms,
        terminal_bound,
        agent_hidden,
        chat_palette_hidden: Vec::new(),
        pins: vec!["1.0.62".to_string()],
        skills_override_builtins: false,
        discover_fn: discover,
    }
}
