use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::walk::ancestors_to_repo_root;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandSource {
    Builtin,
    User,
    Project,
    Skill,
    Plugin,
}

impl CommandSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
            Self::Skill => "skill",
            Self::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommandTrigger {
    #[serde(rename = "$")]
    Dollar,
    #[serde(rename = "@")]
    At,
}

impl CommandTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dollar => "$",
            Self::At => "@",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandOrigin {
    User,
    Project,
    Bundled,
    Plugin,
}

impl CommandOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Bundled => "bundled",
            Self::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandVisibility {
    Offered,
    Terminal,
    AgentHidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandTransport {
    Scan,
    Static,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommandProvenance {
    pub transport: CommandTransport,
    pub verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandShadows {
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CommandFormMatch {
    Bare,
    Sub { sub: String },
    Other,
}

impl Serialize for CommandFormMatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bare => serializer.serialize_str("bare"),
            Self::Other => serializer.serialize_str("other"),
            Self::Sub { sub } => {
                #[derive(Serialize)]
                struct SubObj<'a> {
                    sub: &'a str,
                }
                SubObj { sub }.serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for CommandFormMatch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Str(String),
            Sub { sub: String },
        }
        match Helper::deserialize(deserializer)? {
            Helper::Str(s) if s == "bare" => Ok(Self::Bare),
            Helper::Str(s) if s == "other" => Ok(Self::Other),
            Helper::Str(s) => Err(serde::de::Error::custom(format!(
                "invalid CommandFormMatch: {s}"
            ))),
            Helper::Sub { sub } => Ok(Self::Sub { sub }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandInteraction {
    None,
    Dialog,
    Terminal,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommandForm {
    #[serde(rename = "match")]
    pub match_kind: CommandFormMatch,
    pub interaction: CommandInteraction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
}

impl CommandForm {
    pub fn bare(interaction: CommandInteraction) -> Self {
        Self {
            match_kind: CommandFormMatch::Bare,
            interaction,
            dialog: None,
        }
    }

    pub fn bare_dialog(dialog: &str) -> Self {
        Self {
            match_kind: CommandFormMatch::Bare,
            interaction: CommandInteraction::Dialog,
            dialog: Some(dialog.to_string()),
        }
    }

    pub fn other(interaction: CommandInteraction) -> Self {
        Self {
            match_kind: CommandFormMatch::Other,
            interaction,
            dialog: None,
        }
    }

    pub fn other_dialog(dialog: &str) -> Self {
        Self {
            match_kind: CommandFormMatch::Other,
            interaction: CommandInteraction::Dialog,
            dialog: Some(dialog.to_string()),
        }
    }

    pub fn sub(sub: &str, interaction: CommandInteraction) -> Self {
        Self {
            match_kind: CommandFormMatch::Sub {
                sub: sub.to_string(),
            },
            interaction,
            dialog: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub source: CommandSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<CommandTrigger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forms: Option<Vec<CommandForm>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<CommandVisibility>,
    #[serde(rename = "chatPaletteHidden", skip_serializing_if = "Option::is_none")]
    pub chat_palette_hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CommandProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadows: Option<CommandShadows>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl SlashCommand {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        source: CommandSource,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            source,
            trigger: None,
            origin: None,
            forms: None,
            visibility: None,
            chat_palette_hidden: None,
            provenance: None,
            shadows: None,
            id: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRoots {
    #[serde(rename = "agentDir", default)]
    pub agent_dir: Option<String>,
    #[serde(rename = "pluginDir", default)]
    pub plugin_dir: Option<String>,
    #[serde(default)]
    pub environ: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentCommandContext {
    pub home: String,
    pub cwd: Option<String>,
    pub repo_root: Option<String>,
    pub env: Option<Vec<String>>,
    pub roots: ProcessRoots,
    pub version: Option<String>,
    pub server_env: Option<HashMap<String, String>>,
}

impl AgentCommandContext {
    pub fn new(home: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            cwd: None,
            repo_root: None,
            env: None,
            roots: ProcessRoots::default(),
            version: None,
            server_env: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinVersion {
    Single(&'static str),
    Multiple(&'static [&'static str]),
}

impl PinVersion {
    pub fn as_slice(&self) -> Vec<&'static str> {
        match self {
            Self::Single(s) => vec![s],
            Self::Multiple(ms) => ms.to_vec(),
        }
    }
}

pub struct AgentCommandSource {
    pub builtins: Vec<String>,
    pub descriptions: BTreeMap<String, String>,
    pub forms: BTreeMap<String, Vec<CommandForm>>,
    pub terminal_bound: Vec<String>,
    pub agent_hidden: Vec<String>,
    pub chat_palette_hidden: Vec<String>,
    pub pin: Option<PinVersion>,
    pub skills_override_builtins: bool,
    pub discover_fn: fn(&AgentCommandContext) -> Vec<SlashCommand>,
}

impl AgentCommandSource {
    pub fn discover(&self, ctx: &AgentCommandContext) -> Vec<SlashCommand> {
        (self.discover_fn)(ctx)
    }
}

fn default_description(name: &str) -> Option<&'static str> {
    match name {
        "clear" => Some("Clear the conversation"),
        "compact" => Some("Compact conversation context"),
        "config" => Some("Open configuration"),
        "cost" => Some("Show token usage and cost"),
        "help" => Some("Show available commands"),
        "init" => Some("Initialize project instructions"),
        "memory" => Some("Edit agent memory"),
        "model" => Some("Choose a model"),
        "permissions" => Some("Manage tool permissions"),
        "review" => Some("Review changes"),
        "status" => Some("Show session status"),
        "doctor" => Some("Check the installation"),
        "login" => Some("Sign in"),
        "logout" => Some("Sign out"),
        "pr-comments" => Some("Fetch pull request comments"),
        "release-notes" => Some("Show release notes"),
        "terminal-setup" => Some("Configure terminal integration"),
        "vim" => Some("Toggle Vim mode"),
        "new" => Some("Start a new session"),
        "sessions" => Some("List sessions"),
        "exit" => Some("Exit the agent"),
        "diff" => Some("Show the current diff"),
        "quit" => Some("Exit the agent"),
        "goal" => Some("[condition|clear] — Keep working until a condition is met"),
        "effort" => Some("Set effort level for model usage"),
        _ => None,
    }
}

fn major_minor(version: Option<&str>) -> Option<String> {
    let v = version?;
    let bytes = v.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    let major = &v[..i];
    i += 1;
    let minor_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == minor_start {
        return None;
    }
    if i < bytes.len() && bytes[i].is_ascii_digit() {
        return None;
    }
    let minor = &v[minor_start..i];
    Some(format!("{major}.{minor}"))
}

fn source_visibility(source: &AgentCommandSource, name: &str) -> CommandVisibility {
    if source.terminal_bound.iter().any(|s| s == name) {
        CommandVisibility::Terminal
    } else if source.agent_hidden.iter().any(|s| s == name) {
        CommandVisibility::AgentHidden
    } else {
        CommandVisibility::Offered
    }
}

pub fn agent_source(agent: &str) -> Option<AgentCommandSource> {
    match agent {
        "claude" => Some(crate::claude::source()),
        "codex" => Some(crate::codex::source()),
        "opencode" => Some(crate::opencode::source()),
        "agy" => Some(crate::agy::source()),
        "pi" => Some(crate::pi::source()),
        "omp" => Some(crate::omp::source()),
        _ => None,
    }
}

pub fn builtin_commands(agent: Option<&str>, version: Option<&str>) -> Vec<SlashCommand> {
    let Some(agent) = agent else {
        return Vec::new();
    };
    let Some(source) = agent_source(agent) else {
        return Vec::new();
    };
    let running = major_minor(version);
    let verified = running.as_ref().is_some_and(|r| {
        source.pin.as_ref().is_some_and(|p| {
            p.as_slice()
                .iter()
                .any(|pin| major_minor(Some(pin)).as_deref() == Some(r.as_str()))
        })
    });

    let mut seen = HashSet::new();
    let mut builtin_names = Vec::new();
    for name in source
        .builtins
        .iter()
        .chain(source.terminal_bound.iter())
        .chain(source.agent_hidden.iter())
    {
        if seen.insert(name.clone()) {
            builtin_names.push(name.clone());
        }
    }

    builtin_names
        .into_iter()
        .map(|name| {
            let description = source
                .descriptions
                .get(&name)
                .cloned()
                .or_else(|| default_description(&name).map(str::to_string))
                .unwrap_or_else(|| format!("Run /{name}"));
            let forms = source
                .forms
                .get(&name)
                .cloned()
                .unwrap_or_else(|| vec![CommandForm::bare(CommandInteraction::Unknown)]);
            SlashCommand {
                visibility: Some(source_visibility(&source, &name)),
                forms: Some(forms),
                provenance: Some(CommandProvenance {
                    transport: CommandTransport::Static,
                    verified,
                }),
                name,
                description,
                source: CommandSource::Builtin,
                trigger: None,
                origin: None,
                chat_palette_hidden: None,
                shadows: None,
                id: None,
            }
        })
        .collect()
}

pub fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    for (ca, cb) in a.chars().zip(b.chars()) {
        let la = ca.to_ascii_lowercase();
        let lb = cb.to_ascii_lowercase();
        if la != lb {
            return la.cmp(&lb);
        }
        if ca != cb {
            // In en-US localeCompare, lowercase sorts before uppercase
            return if ca.is_ascii_lowercase() {
                std::cmp::Ordering::Less
            } else if cb.is_ascii_lowercase() {
                std::cmp::Ordering::Greater
            } else {
                ca.cmp(&cb)
            };
        }
    }
    a.len().cmp(&b.len())
}

pub fn pane_commands(
    agent: Option<&str>,
    cwd: Option<&str>,
    home: &str,
    process: ProcessRoots,
    version: Option<&str>,
    server_env: Option<HashMap<String, String>>,
) -> Vec<SlashCommand> {
    let Some(agent_name) = agent else {
        return Vec::new();
    };
    let Some(source) = agent_source(agent_name) else {
        return Vec::new();
    };
    let mut builtins: IndexMap<String, SlashCommand> = builtin_commands(Some(agent_name), version)
        .into_iter()
        .map(|cmd| (cmd.name.clone(), cmd))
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

pub fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}
