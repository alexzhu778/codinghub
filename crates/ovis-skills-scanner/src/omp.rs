use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::glob::Glob;
use crate::skill_ignore::SkillIgnore;
use crate::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandSource, PinVersion, SlashCommand,
};
use crate::walk::{
    LooseMarkdown, WalkDepth, WalkRules, description, environ_record, join_path, path_basename,
    path_basename_strip, path_dirname, plain_object, read_frontmatter, read_skill_text,
    relative_path, resolve_from, walk_skills,
};
use crate::yaml::parse_yaml;

const BUILTINS: &[&str] = &[
    "settings",
    "model",
    "effort",
    "agents",
    "tree",
    "mcp",
    "resume",
    "plugins",
    "skills",
    "skillful",
    "ratchet",
    "modelpreset",
    "forget-approvals",
    "seance",
    "login",
    "logout",
    "goal",
    "session",
    "usage",
    "security",
    "setup",
    "plan",
    "plan-review",
    "vibe",
    "guided-goal",
    "loop",
    "queue",
    "switch",
    "fast",
    "slow",
    "extended-context",
    "computer",
    "prewalk",
    "advisor",
    "export",
    "trace",
    "dump",
    "share",
    "collab",
    "join",
    "leave",
    "browser",
    "copy",
    "open",
    "todo",
    "jobs",
    "stats",
    "changelog",
    "hotkeys",
    "tools",
    "context",
    "extensions",
    "git",
    "hub",
    "branch",
    "fork",
    "ssh",
    "new",
    "fresh",
    "clear",
    "delete",
    "compact",
    "shake",
    "handoff",
    "pin",
    "btw",
    "tan",
    "omfg",
    "cleanse",
    "retry",
    "debug",
    "memory",
    "rename",
    "move",
    "wt",
    "add-dir",
    "remove-dir",
    "dirs",
    "exit",
    "restart",
    "marketplace",
    "reload-plugins",
    "force",
    "live",
    "record",
    "pause",
    "quit",
    "init",
];

const ALIASES: &[&str] = &[
    "providers",
    "models",
    "status",
    "rewind",
    "worktree",
    "plugin",
    "force:",
    "q",
];

const TERMINAL_BOUND: &[&str] = &[
    "settings",
    "setup",
    "plan",
    "plan-review",
    "vibe",
    "goal",
    "guided-goal",
    "loop",
    "queue",
    "collab",
    "join",
    "leave",
    "copy",
    "open",
    "hotkeys",
    "extensions",
    "agents",
    "git",
    "hub",
    "branch",
    "fork",
    "tree",
    "login",
    "logout",
    "new",
    "clear",
    "delete",
    "resume",
    "tan",
    "omfg",
    "cleanse",
    "debug",
    "exit",
    "restart",
    "skills",
    "live",
    "record",
    "pause",
    "quit",
    "seance",
    "changelog",
    "context",
    "tools",
    "usage",
    "stats",
    "session",
    "dirs",
    "mcp",
    "plugins",
    "effort",
    "move",
];

const FOREIGN_USER_PROVIDERS: &[&str] = &[
    "cursor",
    "codex",
    "claude",
    "claude-plugins",
    "gemini",
    "opencode",
    "windsurf",
    "github",
];

static FRONTMATTER_STRIP_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"(?s)^\u{FEFF}?---[ \t]*\r?\n.*?\r?\n---(?:\s*\r?\n|$)")
        .expect("valid FRONTMATTER_STRIP regex")
});

static PROFILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").expect("valid PROFILE regex")
});

static PORTABLE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$").expect("valid PORTABLE_NAME regex")
});

static PORTABLE_SKILL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[\p{L}\p{N}]+(?:-[\p{L}\p{N}]+)*$").expect("valid PORTABLE_SKILL_NAME regex")
});

static NS_SANITIZE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"[^\p{L}\p{N}_-]+").expect("valid NS_SANITIZE regex")
});

fn strings(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn read_config(path: &str) -> Map<String, Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Map::new();
    };
    let parsed = if path.ends_with(".json") {
        serde_json::from_str::<Value>(&text).ok()
    } else {
        parse_yaml(&text).ok()
    };
    plain_object(parsed.as_ref())
}

fn files(directory: &str, recursive: bool) -> Vec<String> {
    let mut ignore = SkillIgnore::new();
    let mut ancestors: Vec<String> = Vec::new();
    let mut dir = directory.to_string();
    loop {
        ancestors.insert(0, dir.clone());
        let parent = path_dirname(&dir);
        if Path::new(&dir).join(".git").exists() || parent == dir {
            break;
        }
        dir = parent;
    }
    let root_base = ancestors.first().map(String::as_str).unwrap_or(directory);
    for anc in &ancestors {
        if let Ok(content) = fs::read_to_string(join_path(anc, ".gitignore")) {
            let rel = relative_path(Path::new(root_base), Path::new(anc));
            let prefix = if anc == root_base {
                String::new()
            } else if rel.is_empty() {
                "/".to_string()
            } else {
                format!("{rel}/")
            };
            ignore.add(&content, &prefix);
        }
    }
    let Ok(rd) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = join_path(directory, &name);
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let rel = relative_path(Path::new(root_base), Path::new(&path));
        let check = if ft.is_dir() { format!("{rel}/") } else { rel };
        if ignore.ignores(&check) {
            continue;
        }
        if recursive && ft.is_dir() {
            out.extend(files(&path, true));
            continue;
        }
        if !name.ends_with(".md") {
            continue;
        }
        if ft.is_file() || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_file())) {
            out.push(path);
        }
    }
    out
}

fn skill_namespace(path: &str, plugin: Option<&str>, provider: &str) -> String {
    let root = match plugin {
        Some(p) => Some(p.to_string()),
        None => {
            let segments: Vec<&str> = path.split(['/', '\\']).collect();
            let skills_idx = segments.iter().rposition(|&s| s == "skills");
            let owner = match skills_idx {
                Some(idx) if idx > 0 => segments.get(idx - 1).copied(),
                _ => segments
                    .len()
                    .checked_sub(3)
                    .and_then(|i| segments.get(i).copied()),
            };
            owner.map(|o| {
                let cached: Vec<&str> = o.split("___").collect();
                if cached.len() == 3 {
                    cached[1].to_string()
                } else {
                    o.to_string()
                }
            })
        }
    };
    let Some(root) = root else {
        return provider.to_string();
    };
    if root.is_empty() || root.starts_with('.') {
        return provider.to_string();
    }
    let replaced = NS_SANITIZE_RE.replace_all(&root, "-");
    let trimmed = replaced.trim_matches('-');
    if trimmed.is_empty() {
        provider.to_string()
    } else {
        trimmed.to_string()
    }
}

struct Admitted {
    raw: String,
    path: String,
    fields: Map<String, Value>,
}

fn identical(left: &Admitted, right: &Admitted) -> bool {
    if left.fields != right.fields {
        return false;
    }
    let Ok(lt) = read_skill_text(Path::new(&left.path), None) else {
        return false;
    };
    let Ok(rt) = read_skill_text(Path::new(&right.path), None) else {
        return false;
    };
    FRONTMATTER_STRIP_RE.replace(&lt, "") == FRONTMATTER_STRIP_RE.replace(&rt, "")
}

fn canonical_path(path: &str) -> String {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    User,
    Project,
}

impl Level {
    fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }

    fn as_command_source(&self) -> CommandSource {
        match self {
            Self::User => CommandSource::User,
            Self::Project => CommandSource::Project,
        }
    }

    fn as_origin(&self) -> CommandOrigin {
        match self {
            Self::User => CommandOrigin::User,
            Self::Project => CommandOrigin::Project,
        }
    }
}

#[derive(Clone)]
struct Root {
    path: String,
    level: Level,
    provider: String,
    origin: Option<CommandOrigin>,
    plugin: Option<String>,
}

impl Root {
    fn new(path: String, level: Level, provider: &str) -> Self {
        Self {
            path,
            level,
            provider: provider.to_string(),
            origin: None,
            plugin: None,
        }
    }
}

fn build_forms() -> BTreeMap<String, Vec<CommandForm>> {
    let terminal_forms = vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::Terminal),
    ];
    let mut map = BTreeMap::new();
    for &name in TERMINAL_BOUND {
        map.insert(name.to_string(), terminal_forms.clone());
    }
    let model_forms = vec![
        CommandForm::bare_dialog("omp-model"),
        CommandForm::other(CommandInteraction::None),
    ];
    map.insert("model".to_string(), model_forms.clone());
    map.insert("switch".to_string(), model_forms);
    map.insert(
        "handoff".to_string(),
        vec![
            CommandForm::bare_dialog("omp-handoff"),
            CommandForm::other_dialog("omp-handoff"),
        ],
    );
    map.insert(
        "btw".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map.insert(
        "modelpreset".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map.insert(
        "marketplace".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ],
    );
    map.insert(
        "advisor".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::sub("configure", CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ],
    );
    map.insert(
        "todo".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Unknown),
            CommandForm::sub("edit", CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::Unknown),
        ],
    );
    map
}

fn build_descriptions() -> BTreeMap<String, String> {
    let pairs: &[(&str, &str)] = &[
        (
            "security",
            "Plan, run, inspect, import, and compare OMP-native security scans",
        ),
        ("settings", "Open settings menu"),
        ("setup", "Open provider setup"),
        ("plan", "Toggle plan mode (agent plans before executing)"),
        (
            "plan-review",
            "Re-open the plan review for the latest plan (plan mode only)",
        ),
        (
            "vibe",
            "Toggle vibe mode (direct persistent fast/good worker sessions; read-only toolset)",
        ),
        (
            "goal",
            "Toggle goal mode (persistent autonomous objective for this session)",
        ),
        (
            "guided-goal",
            "Have the agent interview you in chat, then set up goal mode",
        ),
        (
            "loop",
            "Toggle loop mode. While enabled, the next prompt you send re-submits after every yield. Bound it with a count/duration, or gate it with `--until '<cmd>'` / `--while '<cmd>'` — the command's exit status decides whether the next iteration runs.",
        ),
        ("queue", "Queue a message for after the agent yields"),
        ("model", "Switch model for this session"),
        (
            "switch",
            "Switch model for this session (same as alt+p); accepts fuzzy ids, provider/id, @role, :level",
        ),
        (
            "fast",
            "Toggle fast service (OpenAI service_tier=priority or ultrafast, Anthropic speed=fast, Google priority)",
        ),
        (
            "slow",
            "Toggle slow mode: flex tier on OpenAI/Google; on Anthropic, continue at low priority after the Claude session limit",
        ),
        (
            "skillful",
            "Toggle listing available skills in the system prompt (session only)",
        ),
        ("extended-context", "Toggle extended context windows"),
        (
            "computer",
            "Toggle the native computer-use eval prelude for this session",
        ),
        (
            "ratchet",
            "Build (or reuse) an eval for an LLM flow, then hillclimb it unattended",
        ),
        (
            "prewalk",
            "Arm, restart, or cancel a one-shot model handoff",
        ),
        (
            "modelpreset",
            "Save and switch model presets (role models + thinking level)",
        ),
        (
            "effort",
            "Set reasoning effort (thinking level, intelligence) for this session",
        ),
        (
            "advisor",
            "Toggle the advisor (a second model that reviews each turn and injects notes)",
        ),
        ("export", "Export session to HTML file"),
        ("trace", "Open this session's trace in the stats dashboard"),
        (
            "dump",
            "Copy session transcript to clipboard (and write LLM request JSON to tmp)",
        ),
        (
            "share",
            "Share session via an encrypted link (share server or secret gist)",
        ),
        ("collab", "Share this session live via a relay"),
        ("join", "Join a shared collab session"),
        ("leave", "Leave the collab session"),
        (
            "browser",
            "Toggle browser eval-prelude headless vs visible mode",
        ),
        ("copy", "Pick text or code from the conversation to copy"),
        (
            "open",
            "Open the last link from the conversation in your browser (or pick one with /copy)",
        ),
        ("todo", "View or modify the agent's todo list"),
        ("session", "Session management commands"),
        ("jobs", "Show async background jobs status"),
        ("usage", "Show provider usage and limits"),
        ("stats", "Launch the local stats dashboard"),
        ("changelog", "Show changelog entries"),
        ("hotkeys", "Show all keyboard shortcuts"),
        ("tools", "Show tools currently visible to the agent"),
        ("context", "Show estimated context usage breakdown"),
        ("extensions", "Open Extension Control Center dashboard"),
        (
            "agents",
            "Open the agents hub (per-agent model, prewalk, and advisor)",
        ),
        (
            "git",
            "Open the git UI (split diff viewer, staging, commit composer)",
        ),
        ("hub", "Open the live Agent Hub"),
        (
            "branch",
            "Rewind to a previous message, keeping the old path as a branch",
        ),
        (
            "fork",
            "Fork this session, or open it in a multiplexer pane or window",
        ),
        ("tree", "Navigate session tree (switch branches)"),
        ("login", "Login with OAuth provider"),
        ("logout", "Logout from OAuth provider"),
        ("mcp", "Manage MCP servers (add, list, remove, test)"),
        ("ssh", "Manage SSH hosts (add, list, remove)"),
        ("new", "Start a new session"),
        (
            "fresh",
            "Reset provider stream state without changing the local transcript",
        ),
        (
            "clear",
            "Clear the conversation context in place, keeping the session",
        ),
        ("delete", "Delete the current session and start a new one"),
        ("compact", "Manually compact the session context"),
        (
            "shake",
            "Drop heavy content from context (tool results, large blocks)",
        ),
        (
            "handoff",
            "Summarize the session into a handoff document and compact in place",
        ),
        ("resume", "Resume a different session"),
        (
            "pin",
            "Pin or unpin a session at the top of the resume list",
        ),
        (
            "btw",
            "Ask a side question, or browse this session's BTW history",
        ),
        ("tan", "Run a full background agent on tangential work"),
        (
            "omfg",
            "Forge a TTSR rule from a complaint to stop a recurring behavior",
        ),
        (
            "cleanse",
            "Detect and fix project diagnostics with weighted parallel subagents",
        ),
        ("retry", "Retry the last failed agent turn"),
        ("debug", "Open debug tools selector"),
        ("memory", "Inspect and operate memory maintenance"),
        (
            "rename",
            "Rename the current session (omit title to generate)",
        ),
        ("move", "Move the current session to a different directory"),
        (
            "wt",
            "Move this session into a new worktree, changes included",
        ),
        (
            "add-dir",
            "Add a workspace directory to this session (multi-root)",
        ),
        (
            "remove-dir",
            "Remove a workspace directory from this session",
        ),
        ("dirs", "List this session's workspace directories"),
        ("exit", "Exit the application"),
        (
            "restart",
            "Restart omp with the same launch flags, resuming this session",
        ),
        (
            "marketplace",
            "Manage marketplace plugin sources and installed plugins",
        ),
        ("plugins", "View and manage installed plugins"),
        (
            "reload-plugins",
            "Reload all plugins (skills, commands, hooks, tools, agents, MCP)",
        ),
        (
            "skills",
            "Search, install, and update skills from the skills.omp.sh registry",
        ),
        ("force", "Force next turn to use a specific tool"),
        ("live", "Start Codex-backed realtime voice mode"),
        (
            "record",
            "Start or stop recording this screen to a replayable file (omp play)",
        ),
        (
            "pause",
            "Freeze all agents (main, subagents, advisor) until resumed",
        ),
        (
            "forget-approvals",
            "Forget every file and folder approval Ask and remember has recorded",
        ),
        ("quit", "Quit the application"),
        ("seance", "Consult a saved session without resuming it"),
        ("init", "Generate AGENTS.md for current codebase"),
    ];
    pairs
        .iter()
        .map(|&(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let home = &ctx.home;
    let cwd = ctx.cwd.as_deref().unwrap_or(home);
    let env = environ_record(ctx.env.as_deref());
    let expand = |path: &str| -> String {
        let p = if path == "~" {
            home.to_string()
        } else if let Some(rest) = path.strip_prefix("~/") {
            join_path(home, rest)
        } else {
            path.to_string()
        };
        resolve_from(cwd, &p)
    };

    let config_root = join_path(
        home,
        env.get("PI_CONFIG_DIR")
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or(".omp"),
    );
    let base_config = read_config(&join_path(&config_root, "agent/config.yml"));
    let profile = env
        .get("OMP_PROFILE")
        .cloned()
        .or_else(|| env.get("PI_PROFILE").cloned())
        .or_else(|| {
            base_config
                .get("profile")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let named = !profile.is_empty()
        && profile != "default"
        && PROFILE_RE.is_match(&profile)
        && profile != "."
        && profile != "..";
    let agent_dir = ctx
        .roots
        .agent_dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if named {
                join_path(&config_root, &format!("profiles/{profile}/agent"))
            } else if let Some(dir) = env.get("PI_CODING_AGENT_DIR").filter(|s| !s.is_empty()) {
                expand(dir)
            } else {
                join_path(&config_root, "agent")
            }
        });

    let settings = read_config(&join_path(&agent_dir, "config.yml"));
    let project_settings = read_config(&join_path(cwd, ".omp/config.yml"));
    let mut skills_settings = plain_object(settings.get("skills"));
    for (k, v) in plain_object(project_settings.get("skills")) {
        skills_settings.insert(k, v);
    }
    let mut command_settings = plain_object(settings.get("commands"));
    for (k, v) in plain_object(project_settings.get("commands")) {
        command_settings.insert(k, v);
    }

    let mut ancestors: Vec<String> = Vec::new();
    let mut dir = cwd.to_string();
    loop {
        ancestors.push(dir.clone());
        let parent = path_dirname(&dir);
        if Path::new(&dir).join(".git").exists() || dir == *home || parent == dir {
            break;
        }
        dir = parent;
    }

    let project_roots = |subdir: &str, provider: &str| -> Vec<Root> {
        ancestors
            .iter()
            .filter(|p| p.as_str() != home)
            .map(|p| Root::new(join_path(p, subdir), Level::Project, provider))
            .collect()
    };

    let native_user = Root::new(agent_dir.clone(), Level::User, "native");
    let native_project = Root::new(join_path(cwd, ".omp"), Level::Project, "native");
    let native = vec![native_project.clone(), native_user.clone()];
    let mut native_skills: Vec<Root> = ancestors
        .iter()
        .map(|d| Root::new(join_path(d, ".omp"), Level::Project, "native"))
        .collect();
    native_skills.push(native_user.clone());

    let claude_dir = env
        .get("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(|s| expand(s))
        .unwrap_or_else(|| join_path(home, ".claude"));
    let mut claude = vec![Root::new(claude_dir.clone(), Level::User, "claude")];
    claude.extend(project_roots(".claude", "claude"));

    let mut agents: Vec<Root> = Vec::new();
    for d in ancestors.iter().filter(|d| d.as_str() != home) {
        for name in [".agent", ".agents"] {
            agents.push(Root::new(join_path(d, name), Level::Project, "agents"));
        }
    }
    for name in [".agent", ".agents"] {
        agents.push(Root::new(join_path(home, name), Level::User, "agents"));
    }

    let codex = vec![
        Root::new(join_path(home, ".codex"), Level::User, "codex"),
        Root::new(join_path(cwd, ".codex"), Level::Project, "codex"),
    ];
    let opencode = vec![
        Root::new(join_path(home, ".config/opencode"), Level::User, "opencode"),
        Root::new(join_path(cwd, ".opencode"), Level::Project, "opencode"),
    ];
    let github = Root::new(join_path(cwd, ".github"), Level::Project, "github");

    let mut extensions: Vec<Root> = Vec::new();
    let project_ext_is_arr = project_settings
        .get("extensions")
        .is_some_and(Value::is_array);
    let ext_val = if project_ext_is_arr {
        project_settings.get("extensions")
    } else {
        settings.get("extensions")
    };
    for p in strings(ext_val) {
        extensions.push(Root {
            path: expand(&p),
            level: if project_ext_is_arr {
                Level::Project
            } else {
                Level::User
            },
            provider: "omp-plugins".to_string(),
            origin: Some(CommandOrigin::Plugin),
            plugin: None,
        });
    }

    let plugin_root = join_path(&config_root, "plugins");
    let proj_plugin_base = ancestors
        .iter()
        .find(|d| Path::new(d).join(".omp").exists() || Path::new(d).join(".git").exists())
        .map(String::as_str)
        .unwrap_or(cwd);
    let plugin_scopes = vec![
        Root::new(plugin_root, Level::User, "omp-plugins"),
        Root::new(
            join_path(proj_plugin_base, ".omp/plugins"),
            Level::Project,
            "omp-plugins",
        ),
    ];

    let overrides = read_config(&join_path(cwd, ".omp/plugin-overrides.json"));
    let disabled_overrides = strings(overrides.get("disabled"));
    let mut installed: IndexMap<String, Root> = IndexMap::new();
    for scope in &plugin_scopes {
        let runtime = plain_object(
            read_config(&join_path(&scope.path, "omp-plugins.lock.json")).get("plugins"),
        );
        let dependencies =
            plain_object(read_config(&join_path(&scope.path, "package.json")).get("dependencies"));
        let mut names_set: IndexMap<String, ()> = IndexMap::new();
        for k in dependencies.keys() {
            names_set.insert(k.clone(), ());
        }
        for k in runtime.keys() {
            names_set.insert(k.clone(), ());
        }
        for name in names_set.keys() {
            let path = join_path(&scope.path, &format!("node_modules/{name}"));
            let pkg = read_config(&join_path(&path, "package.json"));
            let has_omp_or_pi = pkg
                .get("omp")
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                || pkg
                    .get("pi")
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
            if !has_omp_or_pi
                || plain_object(runtime.get(name)).get("enabled") == Some(&Value::Bool(false))
                || disabled_overrides.contains(name)
            {
                continue;
            }
            installed.insert(
                name.clone(),
                Root {
                    path,
                    level: scope.level,
                    provider: scope.provider.clone(),
                    origin: Some(CommandOrigin::Plugin),
                    plugin: None,
                },
            );
        }
    }
    extensions.extend(installed.into_values());

    let mut marketplaces: IndexMap<String, Vec<Root>> = IndexMap::new();
    let mut enabled_plugins =
        plain_object(read_config(&join_path(&claude_dir, "settings.json")).get("enabledPlugins"));
    for anc in ancestors.iter().rev() {
        for filename in ["settings.json", "settings.local.json"] {
            for (k, v) in plain_object(
                read_config(&join_path(anc, &format!(".claude/{filename}"))).get("enabledPlugins"),
            ) {
                enabled_plugins.insert(k, v);
            }
        }
    }
    let git_root = ancestors
        .iter()
        .find(|d| Path::new(d).join(".git").exists())
        .map(String::as_str)
        .unwrap_or(cwd);

    let mut mp_scopes = vec![Root::new(
        join_path(&claude_dir, "plugins"),
        Level::User,
        "claude-plugins",
    )];
    mp_scopes.extend(plugin_scopes);

    for scope in &mp_scopes {
        let plugins_map = plain_object(
            read_config(&join_path(&scope.path, "installed_plugins.json")).get("plugins"),
        );
        for (id, entries) in plugins_map {
            let mut roots = Vec::new();
            if let Value::Array(arr) = entries {
                for entry in arr {
                    let record = plain_object(Some(&entry));
                    if record.get("enabled") == Some(&Value::Bool(false)) {
                        continue;
                    }
                    let Some(install_path) = record.get("installPath").and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let rec_scope = record.get("scope").and_then(Value::as_str);
                    let level = if rec_scope == Some("project")
                        || rec_scope == Some("local")
                        || scope.level == Level::Project
                    {
                        Level::Project
                    } else {
                        Level::User
                    };
                    if scope.provider == "claude-plugins"
                        && (enabled_plugins.get(&id) == Some(&Value::Bool(false))
                            || (level == Level::Project
                                && enabled_plugins.get(&id) != Some(&Value::Bool(true))
                                && record.get("projectPath").and_then(Value::as_str)
                                    != Some(git_root)))
                    {
                        continue;
                    }
                    roots.push(Root {
                        path: install_path.to_string(),
                        level,
                        provider: "claude-plugins".to_string(),
                        origin: Some(CommandOrigin::Plugin),
                        plugin: id.split('@').next().map(str::to_string),
                    });
                }
            }
            marketplaces.insert(id, roots);
        }
    }
    let marketplace_roots: Vec<Root> = marketplaces.into_values().flatten().collect();

    let plugin_directories = |scope: &Root, kind: &str| -> Vec<String> {
        let manifest = read_config(&join_path(&scope.path, ".claude-plugin/plugin.json"));
        let declared = manifest.get(kind).or_else(|| {
            if kind == "commands" {
                manifest.get("slash-commands")
            } else {
                None
            }
        });
        let configured: Vec<String> = match declared {
            Some(Value::String(s)) => vec![s.clone()],
            other => strings(other),
        };
        let mut dirs = Vec::new();
        if kind == "skills" || configured.is_empty() {
            dirs.push(join_path(&scope.path, kind));
        }
        for p in configured {
            dirs.push(resolve_from(&scope.path, &p));
        }
        let mut uniq = HashSet::new();
        dirs.into_iter()
            .filter(|d| uniq.insert(d.clone()))
            .filter(|d| !relative_path(Path::new(&scope.path), Path::new(d)).starts_with(".."))
            .collect()
    };

    let targets_portable = |scope: &Root| -> bool {
        read_config(&join_path(&scope.path, "plugin.json"))
            .get("$schema")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("https://agent-plugins.org/schemas/"))
    };

    let is_valid_portable = |scope: &Root| -> bool {
        let manifest = read_config(&join_path(&scope.path, "plugin.json"));
        if manifest.get("$schema").and_then(Value::as_str)
            != Some("https://agent-plugins.org/schemas/1.0.0/plugin.schema.json")
        {
            return false;
        }
        let Some(name) = manifest.get("name").and_then(Value::as_str) else {
            return false;
        };
        if name.len() > 64
            || !PORTABLE_NAME_RE.is_match(name)
            || name.contains("--")
            || name.contains("..")
        {
            return false;
        }
        for key in [
            "version",
            "description",
            "homepage",
            "repository",
            "license",
        ] {
            if let Some(v) = manifest.get(key)
                && !v.is_string()
            {
                return false;
            }
        }
        if let Some(kw) = manifest.get("keywords") {
            let Some(arr) = kw.as_array() else {
                return false;
            };
            if arr.iter().any(|item| !item.is_string()) {
                return false;
            }
        }
        if let Some(author) = manifest.get("author") {
            let Some(obj) = author.as_object() else {
                return false;
            };
            if obj
                .iter()
                .any(|(k, v)| !matches!(k.as_str(), "name" | "email" | "url") || !v.is_string())
            {
                return false;
            }
        }
        true
    };

    let portable: Vec<Root> = marketplace_roots
        .iter()
        .chain(extensions.iter())
        .filter(|scope| is_valid_portable(scope))
        .cloned()
        .collect();
    let portable_paths: HashSet<String> = portable.iter().map(|s| s.path.clone()).collect();
    let legacy_extensions: Vec<Root> = extensions
        .iter()
        .filter(|s| !targets_portable(s))
        .cloned()
        .collect();
    let legacy_marketplaces: Vec<Root> = marketplace_roots
        .iter()
        .filter(|s| !targets_portable(s))
        .cloned()
        .collect();

    let mut skill_roots: Vec<Root> = Vec::new();
    skill_roots.extend(native_skills);
    skill_roots.extend(legacy_extensions.clone());
    skill_roots.extend(claude);
    skill_roots.extend(portable.clone());
    skill_roots.extend(legacy_marketplaces.clone());
    skill_roots.extend(agents.clone());
    skill_roots.extend(codex.clone());
    skill_roots.extend(opencode.clone());
    skill_roots.push(github.clone());

    let provider_set = |key: &str| -> HashSet<String> {
        let val = if project_settings.get(key).is_some_and(Value::is_array) {
            project_settings.get(key)
        } else {
            settings.get(key)
        };
        strings(val).into_iter().collect()
    };
    let disabled_providers = provider_set("disabledProviders");
    let enabled_providers = provider_set("enabledProviders");
    let provider_on = |scope: &Root| !disabled_providers.contains(&scope.provider);
    let opted_in = |scope: &Root| -> bool {
        if scope.level != Level::User || !FOREIGN_USER_PROVIDERS.contains(&scope.provider.as_str())
        {
            return false;
        }
        enabled_providers.contains(&scope.provider)
            || enabled_providers.contains("*")
            || enabled_providers.contains("all")
            || (scope.provider == "claude-plugins" && enabled_providers.contains("claude"))
    };
    let third_party = [
        "enableCodexUser",
        "enableClaudeUser",
        "enableClaudeProject",
        "enablePiUser",
        "enablePiProject",
    ]
    .iter()
    .any(|&key| skills_settings.get(key) != Some(&Value::Bool(false)));

    let skill_scope_enabled = |scope: &Root| -> bool {
        let toggle = match (scope.provider.as_str(), scope.level) {
            ("native", Level::User) => Some("enablePiUser"),
            ("native", Level::Project) => Some("enablePiProject"),
            ("agents", Level::User) => Some("enableAgentsUser"),
            ("agents", Level::Project) => Some("enableAgentsProject"),
            ("claude", Level::User) => Some("enableClaudeUser"),
            ("claude", Level::Project) => Some("enableClaudeProject"),
            ("codex", Level::User) => Some("enableCodexUser"),
            _ => None,
        };
        let base = match toggle {
            Some(t) => skills_settings.get(t) != Some(&Value::Bool(false)),
            None => third_party,
        };
        provider_on(scope) && (base || opted_in(scope))
    };

    let mut commands: Vec<SlashCommand> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut admitted: IndexMap<String, Admitted> = IndexMap::new();
    let ignored: Vec<Glob> = strings(skills_settings.get("ignoredSkills"))
        .iter()
        .filter_map(|p| Glob::new(p).ok())
        .collect();
    let included: Vec<Glob> = strings(skills_settings.get("includeSkills"))
        .iter()
        .filter_map(|p| Glob::new(p).ok())
        .collect();
    let mut disabled_exts = strings(settings.get("disabledExtensions"));
    disabled_exts.extend(strings(project_settings.get("disabledExtensions")));

    let skill_walk_rules = WalkRules {
        depth: WalkDepth::One,
        loose_markdown: LooseMarkdown::None,
        ignore_files: false,
        require_description: true,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };

    let mut add_skills = |scope: &Root, directories: Vec<String>| {
        for directory in directories {
            for skill in walk_skills(Path::new(&directory), &skill_walk_rules, None) {
                let name = skill.name.trim().to_string();
                if name.is_empty()
                    || name.starts_with('.')
                    || name.contains(['/', '\\'])
                    || skill.fields.get("enabled") == Some(&Value::Bool(false))
                    || disabled_exts.iter().any(|d| d == &format!("skill:{name}"))
                    || ignored.iter().any(|g| g.is_match(&name))
                {
                    continue;
                }
                let canonical = skill
                    .id
                    .clone()
                    .unwrap_or_else(|| canonical_path(&skill.path));
                if portable_paths.contains(&scope.path) {
                    let allowed = [
                        "name",
                        "description",
                        "license",
                        "allowed-tools",
                        "metadata",
                        "compatibility",
                    ];
                    let Some(declared) = skill.fields.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if declared != path_basename(&path_dirname(&skill.path))
                        || declared.len() > 64
                        || declared != declared.to_lowercase()
                        || !PORTABLE_SKILL_NAME_RE.is_match(declared)
                        || skill.description.len() > 1024
                        || skill.fields.keys().any(|k| !allowed.contains(&k.as_str()))
                        || ["license", "allowed-tools", "compatibility"]
                            .iter()
                            .any(|&k| skill.fields.get(k).is_some_and(|v| !v.is_string()))
                        || skill
                            .fields
                            .get("compatibility")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.len() > 500)
                    {
                        continue;
                    }
                    if let Some(meta) = skill.fields.get("metadata") {
                        let Some(obj) = meta.as_object() else {
                            continue;
                        };
                        if obj.values().any(|v| !v.is_string()) {
                            continue;
                        }
                    }
                    let Ok(real_scope) = fs::canonicalize(&scope.path) else {
                        continue;
                    };
                    if relative_path(&real_scope, Path::new(&canonical)).starts_with("..") {
                        continue;
                    }
                }
                if seen_paths.contains(&canonical) {
                    continue;
                }
                let candidate = Admitted {
                    raw: name.clone(),
                    path: skill.path.clone(),
                    fields: skill.fields.clone(),
                };
                let same: Vec<&Admitted> = admitted
                    .values()
                    .filter(|entry| entry.raw == name)
                    .collect();
                if scope.provider == "managed" && !same.is_empty() {
                    continue;
                }
                let mut final_name = name.clone();
                if !same.is_empty() {
                    if same.iter().any(|entry| identical(entry, &candidate)) {
                        continue;
                    }
                    let ns = skill_namespace(&skill.path, scope.plugin.as_deref(), &scope.provider);
                    final_name = format!("{ns}/{name}");
                    let mut count = 2usize;
                    while admitted.contains_key(&final_name) {
                        final_name = format!("{ns}/{name}~{count}");
                        count += 1;
                    }
                }
                if disabled_exts
                    .iter()
                    .any(|d| d == &format!("skill:{final_name}"))
                    || ignored.iter().any(|g| g.is_match(&final_name))
                {
                    continue;
                }
                admitted.insert(final_name.clone(), candidate);
                seen_paths.insert(canonical.clone());
                let mut cmd = SlashCommand::new(
                    format!("skill:{final_name}"),
                    skill.description,
                    CommandSource::Skill,
                );
                cmd.origin = Some(scope.origin.unwrap_or_else(|| scope.level.as_origin()));
                cmd.id = Some(canonical);
                commands.push(cmd);
            }
        }
    };

    if skills_settings.get("enabled") != Some(&Value::Bool(false))
        && skills_settings.get("enableSkillCommands") != Some(&Value::Bool(false))
    {
        for directory in strings(skills_settings.get("customDirectories")) {
            let expanded = expand(&directory);
            let scope = Root::new(expanded.clone(), Level::User, "custom");
            add_skills(&scope, vec![expanded]);
        }
        for scope in skill_roots.iter().filter(|s| skill_scope_enabled(s)) {
            let dirs = if scope.plugin.is_some() && !portable_paths.contains(&scope.path) {
                plugin_directories(scope, "skills")
            } else {
                vec![join_path(&scope.path, "skills")]
            };
            add_skills(scope, dirs);
        }
        let managed_scope = Root::new(agent_dir.clone(), Level::User, "managed");
        add_skills(
            &managed_scope,
            vec![join_path(&agent_dir, "managed-skills")],
        );

        if !included.is_empty() {
            commands.retain(|cmd| {
                let stripped = cmd.name.strip_prefix("skill:").unwrap_or(&cmd.name);
                included.iter().any(|g| g.is_match(stripped))
            });
        }
    }

    let mut all_builtin_names: HashSet<String> = BUILTINS
        .iter()
        .chain(ALIASES.iter())
        .map(|&s| s.to_string())
        .collect();
    let mut add_command = |cmd: SlashCommand| {
        if all_builtin_names.contains(&cmd.name) {
            return;
        }
        all_builtin_names.insert(cmd.name.clone());
        commands.push(cmd);
    };

    let claude_commands = vec![
        Root::new(claude_dir, Level::User, "claude"),
        Root::new(join_path(cwd, ".claude"), Level::Project, "claude"),
    ];
    let mut cmd_scopes: Vec<Root> = Vec::new();
    cmd_scopes.extend(native);
    cmd_scopes.extend(legacy_extensions.clone());
    cmd_scopes.extend(claude_commands);
    cmd_scopes.extend(legacy_marketplaces);
    cmd_scopes.extend(agents.clone());
    cmd_scopes.extend(codex.clone());
    cmd_scopes.extend(opencode);

    for scope in &cmd_scopes {
        if !provider_on(scope) {
            continue;
        }
        if matches!(scope.provider.as_str(), "claude" | "opencode") {
            let prov = if scope.provider == "claude" {
                "Claude"
            } else {
                "Opencode"
            };
            let lvl = if scope.level == Level::User {
                "User"
            } else {
                "Project"
            };
            let key = format!("enable{prov}{lvl}");
            if command_settings.get(&key) == Some(&Value::Bool(false)) && !opted_in(scope) {
                continue;
            }
        }
        let directories = if scope.plugin.is_some() {
            plugin_directories(scope, "commands")
        } else {
            vec![join_path(&scope.path, "commands")]
        };
        for directory in directories {
            for path in files(&directory, scope.provider == "claude") {
                let fields = read_frontmatter(Path::new(&path), None);
                let name = if matches!(scope.provider.as_str(), "codex" | "opencode") {
                    fields
                        .as_ref()
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| path_basename_strip(&path, ".md"))
                } else {
                    path_basename_strip(&path, ".md")
                };
                let Ok(text) = read_skill_text(Path::new(&path), None) else {
                    continue;
                };
                let fallback = description(&text);
                let desc = match fields
                    .as_ref()
                    .and_then(|f| f.get("description"))
                    .and_then(Value::as_str)
                {
                    Some(d) => d.trim().to_string(),
                    None => truncate_60(&fallback),
                };
                let cmd_name = match &scope.plugin {
                    Some(p) => format!("{p}:{name}"),
                    None => name,
                };
                let id = canonical_path(&path);
                let mut cmd = SlashCommand::new(cmd_name, desc, scope.level.as_command_source());
                cmd.id = Some(id);
                add_command(cmd.clone());
                let rel = relative_path(Path::new(&directory), Path::new(&path));
                if scope.provider == "claude" && rel.contains('/') {
                    let mut nested = cmd;
                    nested.name = rel.strip_suffix(".md").unwrap_or(&rel).replace('/', ":");
                    add_command(nested);
                }
            }
        }
    }

    let mut prompt_scopes: Vec<Root> = vec![native_user, native_project];
    prompt_scopes.extend(legacy_extensions);
    prompt_scopes.extend(agents);
    prompt_scopes.extend(codex);
    prompt_scopes.push(github);

    for scope in &prompt_scopes {
        if !provider_on(scope) {
            continue;
        }
        let directory = join_path(&scope.path, "prompts");
        for path in files(&directory, scope.provider == "native") {
            if scope.provider == "github" && !path.ends_with(".prompt.md") {
                continue;
            }
            let rel = relative_path(Path::new(&directory), Path::new(&path));
            let subdir = path_dirname(&rel).replace('/', ":");
            let suffix = if subdir == "." || subdir.is_empty() {
                format!("({})", scope.level.as_str())
            } else {
                format!("({}:{subdir})", scope.level.as_str())
            };
            let fields = read_frontmatter(Path::new(&path), None);
            let Ok(markdown) = read_skill_text(Path::new(&path), None) else {
                continue;
            };
            let fallback = description(&markdown);
            let desc = match fields
                .as_ref()
                .and_then(|f| f.get("description"))
                .and_then(Value::as_str)
            {
                Some(d) => d.to_string(),
                None => truncate_60(&fallback),
            };
            let name = if matches!(scope.provider.as_str(), "github" | "codex") {
                fields
                    .as_ref()
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let ext = if scope.provider == "github" {
                            ".prompt.md"
                        } else {
                            ".md"
                        };
                        path_basename_strip(&path, ext)
                    })
            } else {
                path_basename_strip(&path, ".md")
            };
            let final_desc = if desc.is_empty() {
                suffix
            } else {
                format!("{desc} {suffix}")
            };
            let mut cmd = SlashCommand::new(name, final_desc, scope.level.as_command_source());
            cmd.id = Some(canonical_path(&path));
            add_command(cmd);
        }
    }

    commands
}

fn truncate_60(s: &str) -> String {
    if s.encode_utf16().count() > 60 {
        let prefix: String = s.chars().take(60).collect();
        format!("{prefix}...")
    } else {
        s.to_string()
    }
}

pub fn source() -> AgentCommandSource {
    AgentCommandSource {
        builtins: BUILTINS.iter().map(|&s| s.to_string()).collect(),
        descriptions: build_descriptions(),
        forms: build_forms(),
        terminal_bound: TERMINAL_BOUND.iter().map(|&s| s.to_string()).collect(),
        agent_hidden: Vec::new(),
        chat_palette_hidden: Vec::new(),
        pin: Some(PinVersion::Single("18.12.3")),
        skills_override_builtins: false,
        discover_fn: discover,
    }
}
