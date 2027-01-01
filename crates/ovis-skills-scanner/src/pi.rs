use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::glob::Glob;
use crate::types::{
    AgentCommandContext, AgentCommandSource, CommandForm, CommandInteraction, CommandOrigin,
    CommandSource, PinVersion, SlashCommand, current_platform,
};
use crate::walk::{
    LooseMarkdown, WalkDepth, WalkRules, WalkedSkill, ancestors_to_repo_root, canonical_file,
    environ_value, join_path, path_basename, path_basename_strip, path_dirname, pi_templates,
    plain_object, read_frontmatter, read_json_sync, resolve_from, walk_skills,
};

const PI_DESCRIPTIONS_LIST: &[(&str, &str)] = &[
    ("settings", "Open settings menu"),
    ("model", "Select model (opens selector UI)"),
    ("thinking", "Set thinking level"),
    ("scoped-models", "Enable/disable models for Ctrl+P cycling"),
    ("login", "Configure provider authentication"),
    ("logout", "Remove provider authentication"),
    ("new", "Start a new session"),
    ("resume", "Resume a different session"),
    ("name", "Set session display name"),
    ("session", "Show session info and stats"),
    ("fork", "Create a new fork from a previous user message"),
    (
        "clone",
        "Duplicate the current session at the current position",
    ),
    ("compact", "Manually compact the session context"),
    ("import", "Import and resume a session from a JSONL file"),
    ("copy", "Copy last agent message to clipboard"),
    (
        "export",
        "Export session (HTML default, or specify path: .html/.jsonl)",
    ),
    (
        "share",
        "Share session via a Radius artifact or a GitHub gist",
    ),
    ("bug", "Report a bug to the Pi developers"),
    ("trust", "Save project trust decision for future sessions"),
    (
        "reload",
        "Reload keybindings, extensions, skills, prompts, themes, and context files",
    ),
    ("hotkeys", "Show all keyboard shortcuts"),
    ("changelog", "Show changelog entries"),
    ("quit", "Quit pi"),
    ("tree", "Navigate session tree (switch branches)"),
    ("debug", "Write debug output to a log file"),
    ("arminsayshi", "Armin says hi"),
    ("dementedelves", "Show the Earendil announcement"),
];

const PI_AGENT_HIDDEN: &[&str] = &["debug", "arminsayshi", "dementedelves"];

const PI_BUILTINS: &[&str] = &[
    "settings",
    "model",
    "tree",
    "thinking",
    "scoped-models",
    "export",
    "import",
    "share",
    "bug",
    "copy",
    "name",
    "session",
    "changelog",
    "hotkeys",
    "fork",
    "clone",
    "trust",
    "login",
    "logout",
    "new",
    "compact",
    "resume",
    "reload",
    "quit",
    "debug",
    "arminsayshi",
    "dementedelves",
];

const PI_TERMINAL_BOUND: &[&str] = &["tree"];

fn build_descriptions() -> BTreeMap<String, String> {
    PI_DESCRIPTIONS_LIST
        .iter()
        .map(|&(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn build_forms() -> BTreeMap<String, Vec<CommandForm>> {
    let mut map = BTreeMap::new();
    map.insert(
        "model".to_string(),
        vec![
            CommandForm::bare_dialog("pi-model"),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map.insert(
        "thinking".to_string(),
        vec![
            CommandForm::bare_dialog("pi-thinking"),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    for name in [
        "tree",
        "fork",
        "resume",
        "settings",
        "scoped-models",
        "session",
        "hotkeys",
        "changelog",
        "logout",
        "copy",
        "share",
        "trust",
        "reload",
        "quit",
        "debug",
        "arminsayshi",
        "dementedelves",
    ] {
        map.insert(
            name.to_string(),
            vec![CommandForm::bare(CommandInteraction::Terminal)],
        );
    }
    for name in ["login", "import", "export", "bug"] {
        map.insert(
            name.to_string(),
            vec![
                CommandForm::bare(CommandInteraction::Terminal),
                CommandForm::other(CommandInteraction::Terminal),
            ],
        );
    }
    map.insert(
        "compact".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::None),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    for name in ["new", "clone"] {
        map.insert(
            name.to_string(),
            vec![CommandForm::bare(CommandInteraction::Unknown)],
        );
    }
    map.insert(
        "name".to_string(),
        vec![
            CommandForm::bare(CommandInteraction::Terminal),
            CommandForm::other(CommandInteraction::None),
        ],
    );
    map
}

fn agent_directory(
    home: &str,
    env: Option<&[String]>,
    server_env: Option<&HashMap<String, String>>,
) -> String {
    let own = environ_value(env, "PI_CODING_AGENT_DIR");
    let dir = own.or_else(|| {
        server_env
            .and_then(|e| e.get("PI_CODING_AGENT_DIR"))
            .filter(|s| !s.is_empty())
            .cloned()
    });
    match dir {
        None => join_path(home, ".pi/agent"),
        Some(d) if d == "~" => home.to_string(),
        Some(d) if d.starts_with("~/") => join_path(home, &d[2..]),
        Some(d) => d,
    }
}

fn saved_decisions(value: Option<&Value>, into: &mut HashMap<String, bool>) {
    let Some(val) = value else {
        return;
    };
    if let Value::Array(arr) = val {
        for entry in arr {
            if let Some(s) = entry.as_str()
                && Path::new(s).is_absolute()
            {
                into.insert(canonical_file(Path::new(s)), true);
            }
        }
        return;
    }
    for (key, entry) in plain_object(Some(val)) {
        let fields = plain_object(Some(&entry));
        let verdict = entry
            .as_bool()
            .or_else(|| fields.get("trusted").and_then(Value::as_bool))
            .or_else(|| fields.get("trust").and_then(Value::as_bool));
        if Path::new(&key).is_absolute() {
            if let Some(v) = verdict {
                into.insert(canonical_file(Path::new(&key)), v);
            }
        } else if entry.is_object() || entry.is_array() {
            saved_decisions(Some(&entry), into);
        }
    }
}

fn project_trusted(agent_dir: &str, settings: &Map<String, Value>, cwd: &str) -> bool {
    let mut decisions = HashMap::new();
    saved_decisions(
        read_json_sync(Path::new(&join_path(agent_dir, "trust.json"))).as_ref(),
        &mut decisions,
    );
    let mut directory = canonical_file(Path::new(cwd));
    loop {
        if let Some(&decision) = decisions.get(&directory) {
            return decision;
        }
        let parent = path_dirname(&directory);
        if parent == directory {
            break;
        }
        directory = parent;
    }
    settings.get("defaultProjectTrust").and_then(Value::as_str) == Some("always")
}

fn as_commands(found: Vec<WalkedSkill>, origin: CommandOrigin) -> Vec<SlashCommand> {
    found
        .into_iter()
        .map(|s| {
            let id = s.id.unwrap_or_else(|| canonical_file(Path::new(&s.path)));
            let mut cmd = SlashCommand::new(
                format!("skill:{}", s.name),
                s.description,
                CommandSource::Skill,
            );
            cmd.origin = Some(origin);
            cmd.id = Some(id);
            cmd
        })
        .collect()
}

fn recursive_skills(root: &str) -> Vec<WalkedSkill> {
    let rules = WalkRules {
        depth: WalkDepth::Recursive,
        loose_markdown: LooseMarkdown::Root,
        ignore_files: false,
        require_description: true,
        skip_names: None,
        below_skills: false,
        unique_folders: false,
    };
    walk_skills(Path::new(root), &rules, None)
}

fn entry_skills(path: &str) -> Vec<WalkedSkill> {
    let Ok(target) = fs::metadata(path) else {
        return Vec::new();
    };
    if target.is_dir() {
        return recursive_skills(path);
    }
    if !target.is_file() || !path.ends_with(".md") {
        return Vec::new();
    }
    let Some(fields) = read_frontmatter(Path::new(path), None) else {
        return Vec::new();
    };
    let Some(desc) = fields.get("description").and_then(Value::as_str) else {
        return Vec::new();
    };
    if desc.trim().is_empty() {
        return Vec::new();
    }
    let name = fields
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if path_basename(path) == "SKILL.md" {
                path_basename(&path_dirname(path))
            } else {
                path_basename_strip(path, ".md")
            }
        });
    vec![WalkedSkill {
        name,
        description: desc.to_string(),
        path: path.to_string(),
        fields,
        id: Some(canonical_file(Path::new(path))),
    }]
}

struct SettingsSkills {
    added: Vec<WalkedSkill>,
    forced: Vec<WalkedSkill>,
    paths: Vec<String>,
    globs: Vec<Glob>,
    agent_dir: String,
}

impl SettingsSkills {
    fn is_excluded(&self, path: &str) -> bool {
        let directory = path_dirname(path);
        let sep_char = std::path::MAIN_SEPARATOR;
        if self.paths.iter().any(|entry| {
            path == entry || directory == *entry || path.starts_with(&format!("{entry}{sep_char}"))
        }) {
            return true;
        }
        let rel_path = path.get(self.agent_dir.len() + 1..).unwrap_or("");
        let rel_dir = directory.get(self.agent_dir.len() + 1..).unwrap_or("");
        self.globs.iter().any(|glob| {
            [path, &directory, rel_path, rel_dir]
                .iter()
                .any(|cand| glob.is_match(cand))
        })
    }
}

fn settings_skills(home: &str, agent_dir: &str, settings: &Map<String, Value>) -> SettingsSkills {
    let entries: Vec<&str> = settings
        .get("skills")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let location = |entry: &str| -> String {
        let expanded = if entry == "~" {
            home.to_string()
        } else if let Some(rest) = entry.strip_prefix("~/") {
            join_path(home, rest)
        } else {
            entry.to_string()
        };
        resolve_from(agent_dir, &expanded)
    };

    let expand = |entry: &str| -> Vec<String> {
        if !entry.contains(['*', '?', '[', '{']) {
            return vec![location(entry)];
        }
        match Glob::new(entry) {
            Ok(g) => g
                .scan_sync(Path::new(agent_dir))
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            Err(_) => Vec::new(),
        }
    };

    let mut added = Vec::new();
    let mut forced = Vec::new();
    let mut globs = Vec::new();
    let mut paths = Vec::new();

    for entry in entries {
        if let Some(pat) = entry.strip_prefix('!') {
            if let Ok(g) = Glob::new(pat) {
                globs.push(g);
            }
        } else if let Some(p) = entry.strip_prefix('-') {
            paths.push(location(p));
        } else if let Some(p) = entry.strip_prefix('+') {
            for path in expand(p) {
                forced.extend(entry_skills(&path));
            }
        } else {
            for path in expand(entry) {
                added.extend(entry_skills(&path));
            }
        }
    }

    SettingsSkills {
        added,
        forced,
        paths,
        globs,
        agent_dir: agent_dir.to_string(),
    }
}

fn discover_skills(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let agent_dir = agent_directory(&ctx.home, ctx.env.as_deref(), ctx.server_env.as_ref());
    let settings =
        plain_object(read_json_sync(Path::new(&join_path(&agent_dir, "settings.json"))).as_ref());
    let listed = settings_skills(&ctx.home, &agent_dir, &settings);

    let mut user: Vec<WalkedSkill> = Vec::new();
    user.extend(recursive_skills(&join_path(&agent_dir, "skills")));
    user.extend(recursive_skills(&join_path(&ctx.home, ".agents/skills")));
    user.extend(listed.added.clone());
    user.retain(|skill| !listed.is_excluded(&skill.path));
    user.extend(listed.forced);

    let mut result = as_commands(user, CommandOrigin::User);
    if let Some(cwd) = ctx.cwd.as_deref()
        && project_trusted(&agent_dir, &settings, cwd)
    {
        for directory in ancestors_to_repo_root(cwd, Some(&ctx.home), current_platform()) {
            result.extend(as_commands(
                recursive_skills(&join_path(&directory, ".pi/skills")),
                CommandOrigin::Project,
            ));
            result.extend(as_commands(
                recursive_skills(&join_path(&directory, ".agents/skills")),
                CommandOrigin::Project,
            ));
        }
    }
    result
}

pub fn discover(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    let agent_dir = agent_directory(&ctx.home, ctx.env.as_deref(), ctx.server_env.as_ref());
    let settings =
        plain_object(read_json_sync(Path::new(&join_path(&agent_dir, "settings.json"))).as_ref());
    let trusted = ctx
        .cwd
        .as_deref()
        .is_some_and(|cwd| project_trusted(&agent_dir, &settings, cwd));

    let mut out = pi_templates(
        Path::new(&join_path(&agent_dir, "prompts")),
        CommandSource::User,
    );
    if trusted && let Some(cwd) = ctx.cwd.as_deref() {
        let proj_prompts = join_path(cwd, ".pi/prompts");
        if Path::new(&proj_prompts).exists() {
            out.extend(pi_templates(
                Path::new(&proj_prompts),
                CommandSource::Project,
            ));
        }
    }
    out.extend(discover_skills(ctx));
    out
}

pub fn source() -> AgentCommandSource {
    AgentCommandSource {
        builtins: PI_BUILTINS.iter().map(|&s| s.to_string()).collect(),
        descriptions: build_descriptions(),
        forms: build_forms(),
        terminal_bound: PI_TERMINAL_BOUND.iter().map(|&s| s.to_string()).collect(),
        agent_hidden: PI_AGENT_HIDDEN.iter().map(|&s| s.to_string()).collect(),
        chat_palette_hidden: Vec::new(),
        pin: Some(PinVersion::Single("1.3.0")),
        skills_override_builtins: false,
        discover_fn: discover,
    }
}
