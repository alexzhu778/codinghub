//! Agent launch orchestration, launch-argument validation, and browser-tool MCP configuration
//! (1:1 port of `server/agent-launch.ts`, scoped to the 9 supported Ovis engines with generic
//! fallback for other kinds).
//!
//! Reuses:
//! - [`ovis_core_connections::engines::{SUPPORTED_ENGINES, is_supported_engine}`]
//! - [`ovis_agent_rules::agent_name::free_agent_name`]
//! - [`ovis_agent_rules::capabilities::RuntimeCapabilities`]
//! - [`ovis_config_readers::claude_settings_file::agent_start_args`]
//! - [`ovis_herdr_client::{AgentStartOptions, BrowserDoor, PaneInfo, SessionSnapshot, ToolDoor}`]
//! - [`ovis_herdr_env::env_traits::{Clock, CommandRunner, Platform}`]
//! - [`js_blank::{is_js_blank, js_trim}`]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use js_blank::{is_js_blank, js_trim};
use ovis_agent_rules::agent_name::free_agent_name;
use ovis_agent_rules::capabilities::RuntimeCapabilities;
use ovis_config_readers::claude_settings_file::{
    agent_start_args as claude_agent_start_args, claude_settings_dir,
};
pub use ovis_core_connections::engines::{SUPPORTED_ENGINES, is_supported_engine};
use ovis_herdr_client::{AgentStartOptions, BrowserDoor, PaneInfo, SessionSnapshot, ToolDoor};
use ovis_herdr_env::env_traits::{Clock, CommandRequest, CommandRunner, Platform};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{LaunchProcessError, RequestFault};
use crate::launched_agents::{LaunchedAgents, STARTUP_MS};

/// Claude Code effort levels accepted by `--effort`.
pub const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// Claude Code effort arguments accepted by `--effort` (including legacy `ultracode` alias).
pub const CLAUDE_EFFORT_ARGS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultracode"];
/// Codex `model_reasoning_effort` levels.
pub const CODEX_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
/// Maximum characters allowed in a first message or Codex prompt after `--`.
pub const MAX_FIRST_MESSAGE_CHARS: usize = 20_000;

/// Built-in Ovis browser tool identifier.
pub const BUILT_IN_BROWSER_TOOL: &str = "ovis";
/// MCP server name used when injecting a browser tool.
pub const BROWSER_TOOL_SERVER: &str = "ovis-browser";
/// Grant prefix used for terminal-owned browser grants.
pub const TERMINAL_GRANT: &str = "terminal";
/// Environment variable names for built-in browser CDP access.
pub const BROWSER_CDP_ENV_URL: &str = "OVIS_BROWSER_CDP_URL";
pub const BROWSER_CDP_ENV_TOKEN_FILE: &str = "OVIS_BROWSER_TOKEN_FILE";

/// Supported browser-tool agents within the 9-engine allowlist.
pub const BROWSER_TOOL_AGENTS: &[&str] = &["claude", "codex"];

const CHROME_DEVTOOLS_PKG: &str = "chrome-devtools-mcp";
const CHROME_DEVTOOLS_VER: &str = "1.13.0";
const PLAYWRIGHT_PKG: &str = "@playwright/mcp";
const PLAYWRIGHT_VER: &str = "0.0.86";

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

fn model_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Za-z0-9][\w.:/-]*(?:\[[A-Za-z0-9]+\])?$").expect("static model regex")
    })
}

fn browser_pane_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Za-z0-9_:-]{1,120}$").expect("static browser pane id regex")
    })
}

fn browser_token_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^([A-Za-z0-9_-]{1,120})\.token$").expect("static browser token file regex")
    })
}

fn browser_owner_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^([A-Za-z0-9_-]{1,120})\.pane$").expect("static browser owner file regex")
    })
}

fn browser_token_value_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Za-z0-9_-]{32,256}$").expect("static browser token value regex")
    })
}

fn mcp_servers_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r#"^(?:"mcp_servers"|'mcp_servers'|mcp_servers)\s*(\.|$)"#)
            .expect("static mcp_servers key regex")
    })
}

fn has_argument_control_char(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}'))
}

fn has_message_control_char(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            '\u{0000}'..='\u{0008}'
                | '\u{000b}'
                | '\u{000c}'
                | '\u{000e}'..='\u{001f}'
                | '\u{007f}'..='\u{009f}'
        )
    })
}

/// Returns `true` if `text` contains no terminal/argument control characters (including TAB/LF/CR).
#[must_use]
pub fn has_no_control_characters(text: &str) -> bool {
    !has_argument_control_char(text)
}

/// Validates a first message or Codex prompt after `--`.
#[must_use]
pub fn first_message_fault(value: Option<&Value>, has_agent: bool) -> Option<String> {
    let val = value?;
    if val.is_null() {
        return None;
    }
    let Some(text) = val.as_str() else {
        return Some("first_message must be a string".to_string());
    };
    let char_len = text.encode_utf16().count();
    if is_js_blank(text) || char_len > MAX_FIRST_MESSAGE_CHARS {
        return Some(format!(
            "first_message must contain text and be at most {MAX_FIRST_MESSAGE_CHARS} characters"
        ));
    }
    if has_message_control_char(text) {
        return Some("first_message must not contain terminal control characters".to_string());
    }
    if !has_agent {
        return Some("first_message needs an agent to send it to".to_string());
    }
    None
}

fn is_value_flag(kind: &str, flag: &str) -> bool {
    match kind {
        "claude" => matches!(
            flag,
            "--model" | "--effort" | "--permission-mode" | "--settings"
        ),
        "codex" => matches!(flag, "--model" | "-m" | "--config" | "-c"),
        _ => false,
    }
}

fn runs_mcp_command(kind: &str, args: &[String], options: &[String]) -> bool {
    let read = match kind {
        "claude" => args,
        "codex" => options,
        _ => return false,
    };
    read.iter()
        .enumerate()
        .any(|(at, arg)| arg == "mcp" && (at == 0 || !is_value_flag(kind, read[at - 1].as_str())))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchFlagKind {
    Model,
    Effort,
    Config,
}

fn match_launch_flag(kind: &str, arg: &str) -> Option<(LaunchFlagKind, Option<String>)> {
    let specs: &[(&str, LaunchFlagKind)] = match kind {
        "claude" => &[
            ("--model", LaunchFlagKind::Model),
            ("--effort", LaunchFlagKind::Effort),
        ],
        "codex" => &[
            ("--model", LaunchFlagKind::Model),
            ("-m", LaunchFlagKind::Model),
            ("--config", LaunchFlagKind::Config),
            ("-c", LaunchFlagKind::Config),
        ],
        _ => return None,
    };

    for &(name, flag) in specs {
        if arg == name {
            return Some((flag, None));
        }
        if name.starts_with("--") {
            let prefix = format!("{name}=");
            if let Some(rest) = arg.strip_prefix(&prefix) {
                return Some((flag, Some(rest.to_string())));
            }
        } else if let Some(rest) = arg.strip_prefix(name) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            return Some((flag, Some(val.to_string())));
        }
    }
    None
}

fn config_value(value: &str) -> String {
    let trimmed = js_trim(value);
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Validates launch arguments for an agent kind.
///
/// Enforces the 9-engine pruning redline: engine-specific flag rules apply only to supported
/// engines (`claude`, `codex`); all other engines fall through to generic control-character checks.
#[must_use]
pub fn launch_args_fault(kind: &str, args: &[String]) -> Option<String> {
    if !args.iter().all(|a| has_no_control_characters(a)) {
        return Some(
            "agent.args must not contain control characters (a tab or a line break included)"
                .to_string(),
        );
    }
    if !is_supported_engine(kind) {
        return None;
    }

    let dd_pos = args.iter().position(|a| a == "--");
    let options = match dd_pos {
        Some(pos) => &args[..pos],
        None => args,
    };

    if kind == "claude"
        && options
            .iter()
            .any(|arg| arg == "--mcp-config" || arg.starts_with("--mcp-config="))
    {
        return Some(
            "agent.args must not carry --mcp-config: the PC adds the browser tool from its settings"
                .to_string(),
        );
    }

    if runs_mcp_command(kind, args, options) {
        return Some(
            "agent.args must not run the agent's mcp command, which writes its own settings"
                .to_string(),
        );
    }

    if kind != "claude" && kind != "codex" {
        return None;
    }

    let efforts = if kind == "claude" {
        CLAUDE_EFFORT_ARGS
    } else {
        CODEX_EFFORTS
    };

    let mut at = 0usize;
    while at < args.len() {
        let arg = &args[at];
        if arg == "--" {
            if kind != "codex" {
                break;
            }
            let prompt = &args[at + 1..];
            let valid_prompt = prompt.len() == 1
                && first_message_fault(Some(&Value::String(prompt[0].clone())), true).is_none();
            if !valid_prompt {
                return Some(
                    "agent.args must end in one prompt after --, nonempty text of at most 20000 characters"
                        .to_string(),
                );
            }
            break;
        }
        let Some((flag, inline_value)) = match_launch_flag(kind, arg) else {
            at += 1;
            continue;
        };
        let value = match inline_value {
            Some(v) => v,
            None => {
                at += 1;
                args.get(at).cloned().unwrap_or_default()
            }
        };

        let mut model: Option<String> = if flag == LaunchFlagKind::Model {
            Some(value.clone())
        } else {
            None
        };
        let mut effort: Option<String> = if flag == LaunchFlagKind::Effort {
            Some(value.clone())
        } else {
            None
        };

        if flag == LaunchFlagKind::Config {
            let (key, setting) = match value.find('=') {
                Some(split) => (
                    js_trim(&value[..split]).to_string(),
                    config_value(&value[split + 1..]),
                ),
                None => (js_trim(&value).to_string(), String::new()),
            };
            if key == "model" {
                model = Some(setting.clone());
            }
            if key == "model_reasoning_effort" {
                effort = Some(setting);
            }
            if mcp_servers_key_re().is_match(&key) {
                return Some(
                    "agent.args must not set mcp_servers: the PC adds the browser tool from its settings"
                        .to_string(),
                );
            }
        }

        if let Some(m) = model
            && !model_name_re().is_match(&m)
        {
            return Some("agent.args --model must name one model".to_string());
        }
        if let Some(e) = effort
            && !efforts.contains(&e.as_str())
        {
            return Some(if kind == "codex" {
                format!(
                    "agent.args model_reasoning_effort must be one of {}",
                    efforts.join(", ")
                )
            } else {
                format!("agent.args --effort must be one of {}", efforts.join(", "))
            });
        }
        at += 1;
    }

    None
}

/// Validates a raw JSON agent payload (matching `server/agent-launch.ts:agentFault`).
#[must_use]
pub fn agent_fault(agent: Option<&Value>) -> Option<String> {
    let val = agent?;
    let Some(obj) = val.as_object() else {
        return Some("agent.kind is required".to_string());
    };
    let Some(kind) = obj.get("kind").and_then(Value::as_str) else {
        return Some("agent.kind is required".to_string());
    };
    if kind.is_empty() {
        return Some("agent.kind is required".to_string());
    }
    if let Some(name) = obj.get("name")
        && !name.is_string()
    {
        return Some(
            "agent.name must be a string and agent.args must be an array of strings".to_string(),
        );
    }
    if let Some(args_val) = obj.get("args") {
        let Some(arr) = args_val.as_array() else {
            return Some(
                "agent.name must be a string and agent.args must be an array of strings"
                    .to_string(),
            );
        };
        let mut parsed = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str() else {
                return Some(
                    "agent.name must be a string and agent.args must be an array of strings"
                        .to_string(),
                );
            };
            parsed.push(s.to_string());
        }
        return launch_args_fault(kind, &parsed);
    }
    None
}

/// Returns `true` if `kind` is an agent offered a browser tool within the 9-engine allowlist.
#[must_use]
pub fn is_browser_tool_agent(kind: &str) -> bool {
    BROWSER_TOOL_AGENTS.contains(&kind)
}

/// Returns `true` if `kind` accepts MCP browser-tool arguments on its command line.
#[must_use]
pub fn takes_mcp_args(kind: &str) -> bool {
    is_browser_tool_agent(kind)
}

/// Reads validated browser tool choices from a stored JSON value.
#[must_use]
pub fn browser_tool_choices(value: &Value) -> BTreeMap<String, String> {
    let Some(obj) = value.as_object() else {
        return BTreeMap::new();
    };
    let mut choices = BTreeMap::new();
    for &agent in BROWSER_TOOL_AGENTS {
        if let Some(tool) = obj.get(agent).and_then(Value::as_str)
            && matches!(tool, "none" | "chrome-devtools" | "playwright" | "ovis")
        {
            choices.insert(agent.to_string(), tool.to_string());
        }
    }
    choices
}

/// Launch specification for the built-in Ovis browser CDP endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltInBrowserLaunch {
    pub command: Vec<String>,
    pub url: String,
    #[serde(rename = "tokenFile")]
    pub token_file: String,
}

/// Active built-in browser grant for a pane launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserGrant {
    pub launch: BuiltInBrowserLaunch,
    pub key: String,
}

/// MCP server descriptor for [`mcp_launch_config`] and [`mcp_launch_args`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

fn npx_command(pkg: &str, version: &str, platform: Platform, extra: &[&str]) -> Vec<String> {
    let mut run = vec![
        "npx".to_string(),
        "-y".to_string(),
        format!("{pkg}@{version}"),
    ];
    run.extend(extra.iter().map(|s| (*s).to_string()));
    if platform.is_win32() {
        let mut win = vec!["cmd".to_string(), "/c".to_string()];
        win.extend(run);
        win
    } else {
        run
    }
}

/// Builds the command array an agent runs for `tool`.
#[must_use]
pub fn browser_tool_command(
    tool: &str,
    platform: Platform,
    built_in: Option<&BuiltInBrowserLaunch>,
) -> Option<Vec<String>> {
    match tool {
        BUILT_IN_BROWSER_TOOL => {
            let playwright = npx_command(PLAYWRIGHT_PKG, PLAYWRIGHT_VER, platform, &[]);
            let mut cmd = match built_in {
                None => vec![
                    "ovis-server".to_string(),
                    "browser-cdp".to_string(),
                    "--".to_string(),
                ],
                Some(b) => {
                    let mut v = b.command.clone();
                    v.push("--endpoint".to_string());
                    v.push(b.url.clone());
                    v.push("--token-file".to_string());
                    v.push(b.token_file.clone());
                    v.push("--".to_string());
                    v
                }
            };
            cmd.extend(playwright);
            Some(cmd)
        }
        "chrome-devtools" => Some(npx_command(
            CHROME_DEVTOOLS_PKG,
            CHROME_DEVTOOLS_VER,
            platform,
            &["--isolated"],
        )),
        "playwright" => Some(npx_command(
            PLAYWRIGHT_PKG,
            PLAYWRIGHT_VER,
            platform,
            &["--isolated"],
        )),
        _ => None,
    }
}

fn toml_literal(text: &str) -> String {
    let needs_escape = text
        .chars()
        .any(|c| c == '\'' || matches!(c, '\u{0000}'..='\u{001f}' | '\u{007f}'));
    if needs_escape {
        serde_json::to_string(text).unwrap_or_else(|_| format!("'{text}'"))
    } else {
        format!("'{text}'")
    }
}

/// Formats the MCP JSON config file content for Claude (or other stdio MCP config agents),
/// preserving exact JavaScript insertion key order (`type`, `command`, `args`, `tools`).
#[must_use]
pub fn mcp_launch_config(agent: &str, servers: &[LaunchServer]) -> String {
    #[derive(Serialize)]
    struct ClaudeServer<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        command: &'a str,
        args: &'a [String],
    }
    #[derive(Serialize)]
    struct LocalServer<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        command: &'a str,
        args: &'a [String],
        tools: [&'static str; 1],
    }
    #[derive(Serialize)]
    #[serde(untagged)]
    enum ServerEntry<'a> {
        Claude(ClaudeServer<'a>),
        Local(LocalServer<'a>),
    }
    #[derive(Serialize)]
    struct ConfigRoot<'a> {
        #[serde(rename = "mcpServers")]
        mcp_servers: indexmap::IndexMap<&'a str, ServerEntry<'a>>,
    }

    let mut mcp_servers = indexmap::IndexMap::with_capacity(servers.len());
    for server in servers {
        let entry = if agent == "claude" {
            ServerEntry::Claude(ClaudeServer {
                kind: "stdio",
                command: &server.command,
                args: &server.args,
            })
        } else {
            ServerEntry::Local(LocalServer {
                kind: "local",
                command: &server.command,
                args: &server.args,
                tools: ["*"],
            })
        };
        mcp_servers.insert(server.name.as_str(), entry);
    }
    let root = ConfigRoot { mcp_servers };
    let pretty = serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string());
    format!("{pretty}\n")
}

/// Builds the CLI arguments that attach `servers` to `agent`.
#[must_use]
pub fn mcp_launch_args(agent: &str, servers: &[LaunchServer], file: &str) -> Vec<String> {
    if agent == "claude" {
        return vec!["--mcp-config".to_string(), file.to_string()];
    }
    let mut out = Vec::new();
    for server in servers {
        out.push("-c".to_string());
        out.push(format!(
            "mcp_servers.{}.command={}",
            server.name,
            toml_literal(&server.command)
        ));
        let args_list: Vec<String> = server.args.iter().map(|a| toml_literal(a)).collect();
        out.push("-c".to_string());
        out.push(format!(
            "mcp_servers.{}.args=[{}]",
            server.name,
            args_list.join(",")
        ));
    }
    out
}

/// Formats the MCP config JSON for `agent` and `tool`.
#[must_use]
pub fn browser_tool_config(
    agent: &str,
    tool: &str,
    platform: Platform,
    built_in: Option<&BuiltInBrowserLaunch>,
) -> Option<String> {
    let cmd = browser_tool_command(tool, platform, built_in)?;
    let (command, args) = cmd.split_first()?;
    Some(mcp_launch_config(
        agent,
        &[LaunchServer {
            name: BROWSER_TOOL_SERVER.to_string(),
            command: command.clone(),
            args: args.to_vec(),
        }],
    ))
}

/// Builds the CLI arguments for `agent` and `tool`.
#[must_use]
pub fn browser_tool_args(
    agent: &str,
    tool: &str,
    platform: Platform,
    file: &str,
    built_in: Option<&BuiltInBrowserLaunch>,
) -> Option<Vec<String>> {
    let cmd = browser_tool_command(tool, platform, built_in)?;
    let (command, args) = cmd.split_first()?;
    Some(mcp_launch_args(
        agent,
        &[LaunchServer {
            name: BROWSER_TOOL_SERVER.to_string(),
            command: command.clone(),
            args: args.to_vec(),
        }],
        file,
    ))
}

/// Inserts `added` before `--` (if present), otherwise appends at the end.
#[must_use]
pub fn with_browser_tool_args(args: &[String], added: &[String]) -> Vec<String> {
    match args.iter().position(|a| a == "--") {
        None => {
            let mut out = args.to_vec();
            out.extend_from_slice(added);
            out
        }
        Some(end) => {
            let mut out = Vec::with_capacity(args.len() + added.len());
            out.extend_from_slice(&args[..end]);
            out.extend_from_slice(added);
            out.extend_from_slice(&args[end..]);
            out
        }
    }
}

/// Converts a [`BrowserGrant`] into a [`BrowserDoor`] on non-Windows platforms.
#[must_use]
pub fn browser_door_for(grant: Option<&BrowserGrant>, platform: Platform) -> Option<BrowserDoor> {
    if platform.is_win32() {
        return None;
    }
    let g = grant?;
    Some(BrowserDoor {
        url: g.launch.url.clone(),
        token_file: g.launch.token_file.clone(),
    })
}

/// Refusal reason when built-in browser calls cannot be offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserCallsRefusal {
    Off,
    NotChosen,
    Unreachable,
}

/// Configuration for the built-in browser host.
#[derive(Debug, Clone)]
pub struct BuiltInBrowserHost {
    pub door_file: Option<PathBuf>,
    pub enabled: bool,
    pub tokens_dir: PathBuf,
    pub command: Vec<String>,
}

/// Manages browser tool settings, MCP config file materialization, and built-in browser tokens.
#[derive(Debug, Clone)]
pub struct BrowserToolsManager {
    pub stored_choices: Value,
    pub dir: PathBuf,
    pub built_in: Option<BuiltInBrowserHost>,
    pub npx_available: bool,
    granted_at: HashMap<String, u64>,
    pending: HashSet<String>,
    seen: HashSet<String>,
}

fn generate_hex_key(kind: &str) -> String {
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{kind}:{seq}:{}", std::process::id());
    let digest = Sha256::digest(seed.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("{kind}-{hex}")
}

fn generate_token_secret(key: &str) -> String {
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("token:{key}:{seq}:{}", std::process::id());
    let digest = Sha256::digest(seed.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// Atomically writes `text` to `file` via a newly created temp file renamed over `file`,
/// replacing any symlink rather than writing through it.
pub fn write_anew(file: &Path, text: &str) -> Result<(), LaunchProcessError> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| LaunchProcessError::io(Some(parent.display().to_string()), e))?;
    }
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let staged = file.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    let write_res = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .and_then(|mut f| {
            use std::io::Write as _;
            f.write_all(text.as_bytes())
        });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&staged);
        return Err(LaunchProcessError::io(
            Some(staged.display().to_string()),
            err,
        ));
    }
    if let Err(err) = fs::rename(&staged, file) {
        let _ = fs::remove_file(&staged);
        return Err(LaunchProcessError::io(
            Some(file.display().to_string()),
            err,
        ));
    }
    Ok(())
}

impl BrowserToolsManager {
    /// Creates a new [`BrowserToolsManager`].
    #[must_use]
    pub fn new(
        stored_choices: Value,
        dir: impl Into<PathBuf>,
        built_in: Option<BuiltInBrowserHost>,
    ) -> Self {
        Self {
            stored_choices,
            dir: dir.into(),
            built_in,
            npx_available: true,
            granted_at: HashMap::new(),
            pending: HashSet::new(),
            seen: HashSet::new(),
        }
    }

    fn door_url(host: &BuiltInBrowserHost) -> Option<String> {
        let door = host.door_file.as_ref()?;
        let raw = fs::read_to_string(door).ok()?;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        let port = parsed.get("port")?.as_u64()?;
        if port > 0 && port < 65_536 {
            Some(format!("http://127.0.0.1:{port}"))
        } else {
            None
        }
    }

    fn owners(tokens_dir: &Path) -> Vec<(String, String)> {
        let Ok(entries) = fs::read_dir(tokens_dir) else {
            return Vec::new();
        };
        let re = browser_owner_file_re();
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(key) = re
                .captures(&name)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
            else {
                continue;
            };
            if let Ok(content) = fs::read_to_string(tokens_dir.join(&name)) {
                out.push((key, js_trim(&content).to_string()));
            }
        }
        out
    }

    /// Holds a launch's token while its agent is starting.
    pub fn hold_built_in_browser_launch(&mut self, key: &str) {
        self.pending.insert(key.to_string());
    }

    /// Releases a held token once the agent has started.
    pub fn release_built_in_browser_launch(&mut self, key: &str, now_ms: u64) {
        if self.pending.remove(key) {
            self.granted_at.insert(key.to_string(), now_ms);
        }
    }

    /// Removes a token key, its `.pane`/`.born` files, and any agent config files written for it.
    pub fn drop_built_in_key(&mut self, key: &str) {
        self.pending.remove(key);
        self.seen.remove(key);
        self.granted_at.remove(key);
        if let Some(host) = &self.built_in {
            for ext in ["token", "pane", "born"] {
                let _ = fs::remove_file(host.tokens_dir.join(format!("{key}.{ext}")));
            }
        }
        if let Ok(entries) = fs::read_dir(&self.dir) {
            let json_suffix = format!("-{key}.json");
            let js_suffix = format!("-{key}.js");
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && (name.ends_with(&json_suffix) || name.ends_with(&js_suffix))
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Revokes all tokens owned by `pane_id` (optionally preserving `TERMINAL_GRANT` when `agent_only`).
    pub fn forget_built_in_browser_token(&mut self, pane_id: &str, agent_only: bool) {
        let Some(host) = self.built_in.clone() else {
            return;
        };
        let terminal_prefix = format!("{TERMINAL_GRANT}-");
        for (key, pane) in Self::owners(&host.tokens_dir) {
            if pane == pane_id && !(agent_only && key.starts_with(&terminal_prefix)) {
                self.drop_built_in_key(&key);
            }
        }
    }

    /// Reconciles active tokens against a snapshot taken at `asked_at`.
    pub fn keep_built_in_browser_tokens(
        &mut self,
        pane_ids: &HashSet<String>,
        asked_at: u64,
        listed: &HashSet<String>,
        with_agent: &HashSet<String>,
    ) {
        let Some(host) = self.built_in.clone() else {
            return;
        };
        let owners = Self::owners(&host.tokens_dir);
        let terminal_prefix = format!("{TERMINAL_GRANT}-");
        for (key, pane) in &owners {
            let at = self.granted_at.get(key).copied();
            if with_agent.contains(pane) && at.is_some_and(|t| asked_at > t) {
                self.seen.insert(key.clone());
            }
            let starting = at.is_some_and(|t| {
                !self.seen.contains(key)
                    && listed.contains(pane)
                    && asked_at.saturating_sub(t) < STARTUP_MS
            });
            let kept = pane_ids.contains(pane)
                || (key.starts_with(&terminal_prefix) && listed.contains(pane));
            if !kept && !self.pending.contains(key) && !starting && at.is_none_or(|t| t < asked_at)
            {
                self.drop_built_in_key(key);
            }
        }

        let owner_keys: HashSet<String> = owners.into_iter().map(|(k, _)| k).collect();
        let token_re = browser_token_file_re();
        if let Ok(entries) = fs::read_dir(&host.tokens_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some(key) = token_re
                        .captures(name)
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str())
                    && !owner_keys.contains(key)
                    && !self.granted_at.contains_key(key)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Moves all tokens owned by `from` to `to`.
    pub fn move_built_in_browser_token(&mut self, from: &str, to: &str, now_ms: u64) {
        let Some(host) = self.built_in.clone() else {
            return;
        };
        if !browser_pane_id_re().is_match(to) {
            return;
        }
        for (key, pane) in Self::owners(&host.tokens_dir) {
            if pane != from {
                continue;
            }
            self.granted_at.insert(key.clone(), now_ms);
            let _ = write_anew(&host.tokens_dir.join(format!("{key}.pane")), to);
        }
    }

    /// Issues a new built-in browser token for `kind` and optional `pane_id`.
    pub fn issue_built_in_launch(
        &mut self,
        kind: &str,
        pane_id: Option<&str>,
        now_ms: u64,
    ) -> Result<Option<BrowserGrant>, LaunchProcessError> {
        let Some(host) = self.built_in.clone() else {
            return Ok(None);
        };
        let url = if host.enabled {
            Self::door_url(&host)
        } else {
            None
        };
        let Some(url) = url else {
            return Ok(None);
        };
        if let Some(pid) = pane_id
            && !browser_pane_id_re().is_match(pid)
        {
            return Ok(None);
        }
        let key = generate_hex_key(kind);
        let token_file = host.tokens_dir.join(format!("{key}.token"));
        let token_file_str = token_file.to_string_lossy().into_owned();
        if token_file_str.contains('\'') || host.command.iter().any(|p| p.contains('\'')) {
            return Ok(None);
        }
        fs::create_dir_all(&host.tokens_dir)
            .map_err(|e| LaunchProcessError::io(Some(host.tokens_dir.display().to_string()), e))?;

        self.granted_at.insert(key.clone(), now_ms);
        if let Err(err) = write_anew(&token_file, &generate_token_secret(&key)) {
            self.drop_built_in_key(&key);
            return Err(err);
        }
        if let Some(pane) = pane_id {
            for (earlier, owner) in Self::owners(&host.tokens_dir) {
                if owner == pane && earlier != key {
                    self.drop_built_in_key(&earlier);
                }
            }
            self.granted_at.insert(key.clone(), now_ms);
            if let Err(err) = write_anew(&host.tokens_dir.join(format!("{key}.pane")), pane) {
                self.drop_built_in_key(&key);
                return Err(err);
            }
        }

        Ok(Some(BrowserGrant {
            launch: BuiltInBrowserLaunch {
                command: host.command,
                url,
                token_file: token_file_str,
            },
            key,
        }))
    }

    /// Returns why browser calls are refused for `kind`, or `None` when allowed.
    #[must_use]
    pub fn browser_calls_refusal(
        &self,
        kind: &str,
        remote_machine: bool,
    ) -> Option<BrowserCallsRefusal> {
        let Some(host) = &self.built_in else {
            return Some(BrowserCallsRefusal::Unreachable);
        };
        if remote_machine {
            return Some(BrowserCallsRefusal::Unreachable);
        }
        if !host.enabled {
            return Some(BrowserCallsRefusal::Off);
        }
        if is_browser_tool_agent(kind)
            && browser_tool_choices(&self.stored_choices)
                .get(kind)
                .map(String::as_str)
                == Some("none")
        {
            return Some(BrowserCallsRefusal::NotChosen);
        }
        if Self::door_url(host).is_none() {
            Some(BrowserCallsRefusal::Unreachable)
        } else {
            None
        }
    }

    /// Issues or reuses a browser grant for `pane_id`.
    pub fn browser_grant_for_pane(
        &mut self,
        kind: &str,
        pane_id: &str,
        born: Option<u64>,
        agent: Option<&str>,
        remote_machine: bool,
        now_ms: u64,
    ) -> Result<Result<(String, String, String), BrowserCallsRefusal>, LaunchProcessError> {
        if let Some(refusal) = self.browser_calls_refusal(agent.unwrap_or(kind), remote_machine) {
            return Ok(Err(refusal));
        }
        let Some(host) = self.built_in.clone() else {
            return Ok(Err(BrowserCallsRefusal::Unreachable));
        };
        let Some(url) = Self::door_url(&host) else {
            return Ok(Err(BrowserCallsRefusal::Unreachable));
        };
        if !browser_pane_id_re().is_match(pane_id) {
            return Ok(Err(BrowserCallsRefusal::Unreachable));
        }

        let token_of = |key: &str| -> Option<String> {
            let raw = fs::read_to_string(host.tokens_dir.join(format!("{key}.token"))).ok()?;
            let trimmed = js_trim(&raw);
            if browser_token_value_re().is_match(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        };
        let born_of = |key: &str| -> Option<String> {
            let raw = fs::read_to_string(host.tokens_dir.join(format!("{key}.born"))).ok()?;
            Some(js_trim(&raw).to_string())
        };
        let terminal_prefix = format!("{TERMINAL_GRANT}-");

        for (key, pane) in Self::owners(&host.tokens_dir) {
            if pane != pane_id {
                continue;
            }
            if let Some(born_ts) = born {
                let is_own = key.starts_with(&terminal_prefix);
                let stale = if is_own {
                    born_of(&key).as_deref() != Some(&born_ts.to_string())
                } else {
                    !self.granted_at.contains_key(&key)
                };
                if stale {
                    if is_own {
                        self.drop_built_in_key(&key);
                    }
                    continue;
                }
            }
            if let Some(token) = token_of(&key) {
                return Ok(Ok((key, url, token)));
            }
        }

        let Some(issued) = self.issue_built_in_launch(
            kind,
            if born.is_none() { Some(pane_id) } else { None },
            now_ms,
        )?
        else {
            return Ok(Err(BrowserCallsRefusal::Unreachable));
        };

        if let Some(born_ts) = born
            && let Err(err) = write_anew(
                &host.tokens_dir.join(format!("{}.born", issued.key)),
                &born_ts.to_string(),
            )
            .and_then(|()| {
                self.granted_at.insert(issued.key.clone(), now_ms);
                write_anew(
                    &host.tokens_dir.join(format!("{}.pane", issued.key)),
                    pane_id,
                )
            })
        {
            self.drop_built_in_key(&issued.key);
            return Err(err);
        }

        match token_of(&issued.key) {
            Some(token) => Ok(Ok((issued.key, url, token))),
            None => Ok(Err(BrowserCallsRefusal::Unreachable)),
        }
    }

    /// Appends configured browser-tool MCP arguments to `args` (writing the config file atomically
    /// for file-based MCP agents like `claude`).
    pub fn configure_browser_tool(
        &mut self,
        kind: &str,
        args: Option<Vec<String>>,
        platform: Platform,
        remote_machine: bool,
        pane_id: &str,
        now_ms: u64,
    ) -> Result<(Option<Vec<String>>, Option<BrowserGrant>), LaunchProcessError> {
        if !takes_mcp_args(kind) {
            return Ok((args, None));
        }
        let choices = browser_tool_choices(&self.stored_choices);
        let Some(tool) = choices.get(kind).cloned() else {
            return Ok((args, None));
        };
        if tool == "none" {
            return Ok((args, None));
        }
        if !self.npx_available {
            return Ok((args, None));
        }
        let mut grant: Option<BrowserGrant> = None;
        if tool == BUILT_IN_BROWSER_TOOL {
            if remote_machine {
                return Ok((args, None));
            }
            let Some(issued) = self.issue_built_in_launch(kind, Some(pane_id), now_ms)? else {
                return Ok((args, None));
            };
            self.hold_built_in_browser_launch(&issued.key);
            grant = Some(issued);
        }

        let mut file_str = String::new();
        if kind != "codex" {
            if remote_machine {
                return Ok((args, grant));
            }
            let filename = match &grant {
                None => format!("{kind}-{tool}.json"),
                Some(g) => format!("{kind}-{tool}-{}.json", g.key),
            };
            let file_path = self.dir.join(filename);
            file_str = file_path.to_string_lossy().into_owned();
            let config =
                browser_tool_config(kind, &tool, platform, grant.as_ref().map(|g| &g.launch))
                    .unwrap_or_default();
            let needs_write = match fs::read_to_string(&file_path) {
                Ok(existing) => existing != config,
                Err(_) => true,
            };
            if needs_write {
                write_anew(&file_path, &config)?;
            }
        }

        let added = browser_tool_args(
            kind,
            &tool,
            platform,
            &file_str,
            grant.as_ref().map(|g| &g.launch),
        )
        .unwrap_or_default();
        let base = args.unwrap_or_default();
        Ok((Some(with_browser_tool_args(&base, &added)), grant))
    }
}

/// Result of [`agent_launch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentLaunchResult {
    Started {
        agent_started: bool,
    },
    Failed {
        agent_started: bool,
        error: RequestFault,
    },
}

impl AgentLaunchResult {
    /// Constructs `{ agent_started: true }`.
    #[must_use]
    pub const fn started() -> Self {
        Self::Started {
            agent_started: true,
        }
    }

    /// Constructs `{ agent_started: false, error }`.
    #[must_use]
    pub const fn failed(error: RequestFault) -> Self {
        Self::Failed {
            agent_started: false,
            error,
        }
    }

    /// Returns `true` if the agent started.
    #[must_use]
    pub const fn is_started(&self) -> bool {
        matches!(
            self,
            Self::Started {
                agent_started: true
            }
        )
    }
}

/// Probe info returned by [`ApprovalHubHooks::probe`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentProbeInfo {
    pub version: Option<String>,
    pub executable: Option<String>,
}

/// Injectable Herdr RPC client for [`agent_launch`].
pub trait HerdrLaunchClient {
    fn agent_start(&mut self, options: AgentStartOptions) -> Result<(), LaunchProcessError>;
    fn pane_get(&self, pane_id: &str) -> Result<PaneInfo, LaunchProcessError>;
    fn session_snapshot(&self) -> Result<SessionSnapshot, LaunchProcessError>;
}

/// Injectable shell-agent starter for shell-launched agents.
pub trait ShellAgentStarter {
    fn is_shell_agent_kind(&self, kind: &str) -> bool;
    fn executable(&self, kind: &str, platform: Platform) -> Option<String>;
    fn start_shell_agent(
        &mut self,
        kind: &str,
        pane_id: &str,
        args: Option<&[String]>,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<u32>, LaunchProcessError>;
}

/// Injectable approval hub hooks.
pub trait ApprovalHubHooks {
    fn handles(&self, kind: &str) -> bool;
    fn probe(&mut self, kind: &str) -> Option<AgentProbeInfo>;
    fn launch_args(
        &mut self,
        kind: &str,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
        cwd: Option<&str>,
    ) -> Option<Vec<String>>;
    fn cmd_launcher(&mut self, mod_path: &str, cmd_path: &str, plain: &[String]) -> Option<String> {
        let _ = (mod_path, cmd_path, plain);
        None
    }
    fn forget(&mut self, pane_id: &str);
}

/// Injectable Codex app-server launcher hooks.
pub trait CodexLauncherHooks {
    fn launch(
        &mut self,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
    ) -> Option<String>;
    fn abandon(&mut self, pane_id: &str, program: &str);
}

/// Injectable failure worder (matching `wordHerdrFailures` in `server/http.ts`).
pub trait FailureWorder {
    fn word_herdr_failure(&self, err: &LaunchProcessError) -> Option<RequestFault>;
}

/// Typed agent launch request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLaunchRequest {
    pub kind: String,
    pub name: Option<String>,
    pub args: Option<Vec<String>>,
}

/// Launch options for [`agent_launch`].
#[derive(Debug, Clone)]
pub struct AgentLaunchOptions {
    pub platform: Platform,
    pub settings_dir: Option<PathBuf>,
    pub home: Option<String>,
}

impl Default for AgentLaunchOptions {
    fn default() -> Self {
        Self {
            platform: Platform::current(),
            settings_dir: None,
            home: None,
        }
    }
}

/// Tool door configuration injected into a launched agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessToolHandle {
    pub id: String,
    pub socket: String,
    pub token_file: String,
    pub args: Option<Vec<String>>,
}

/// Injectable environment for [`agent_launch`], avoiding global mutable state and real host I/O.
pub struct AgentLaunchContext<'a> {
    pub capabilities: RuntimeCapabilities,
    pub remote_machine: bool,
    pub clock: &'a dyn Clock,
    pub herdr: &'a mut dyn HerdrLaunchClient,
    pub shell: Option<&'a mut dyn ShellAgentStarter>,
    pub approvals: Option<&'a mut dyn ApprovalHubHooks>,
    pub codex: Option<&'a mut dyn CodexLauncherHooks>,
    pub aliases: BTreeMap<String, String>,
    pub browser_tools: Option<&'a mut BrowserToolsManager>,
    pub launched_agents: &'a mut LaunchedAgents,
    pub failure_worder: Option<&'a dyn FailureWorder>,
    pub command_runner: Option<&'a dyn CommandRunner>,
    pub harness_tool: Option<HarnessToolHandle>,
    pub on_launched_pid: Option<&'a mut dyn FnMut(u32)>,
    pub on_restore_warning: Option<&'a mut dyn FnMut(String)>,
}

/// Runs an external command through the injected [`CommandRunner`] when available.
pub fn run_launch_command(
    runner: &dyn CommandRunner,
    program: impl Into<String>,
    args: Vec<String>,
) -> Result<ovis_herdr_env::env_traits::CommandOutput, LaunchProcessError> {
    let req = CommandRequest::new(program, args);
    Ok(runner.run(&req)?)
}

/// Orchestrates launching an agent in `pane_id` (1:1 port of `server/agent-launch.ts:agentLaunch`).
///
/// Enforces the 9-engine pruning redline: engine-specific command construction (`claude` Windows
/// settings file, `claude` pane cwd hook, `codex` app-server launcher, and MCP browser-tool args)
/// applies strictly to the 9 supported engines; other kinds fall through to generic launch.
pub fn agent_launch(
    pane_id: &str,
    request: &AgentLaunchRequest,
    options: &AgentLaunchOptions,
    ctx: &mut AgentLaunchContext<'_>,
) -> AgentLaunchResult {
    let mut program: Option<String> = None;
    let mut browser_grant: Option<BrowserGrant> = None;

    let outcome: Result<(), LaunchProcessError> = (|| {
        let kind = request.kind.as_str();
        let plain = request.args.clone();
        let is_shell = ctx
            .shell
            .as_deref()
            .is_some_and(|s| s.is_shell_agent_kind(kind));
        let core_cmd = false;

        if is_shell && ctx.remote_machine {
            return Err(LaunchProcessError::OtherMachine {
                kind: kind.to_string(),
            });
        }

        let core_cmd_program: Option<String> = None;

        let pane_cwd = if kind == "claude" {
            ctx.herdr.pane_get(pane_id).ok().and_then(|pane| {
                pane.extra
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        } else {
            None
        };

        let mut args = plain.clone();
        let mut probed_version: Option<String> = None;
        if !ctx.remote_machine
            && let Some(hub) = ctx.approvals.as_deref_mut()
            && hub.handles(kind)
        {
            let probe = hub.probe(kind);
            probed_version = probe.as_ref().and_then(|p| p.version.clone());
            args = hub.launch_args(
                kind,
                pane_id,
                plain.as_deref(),
                probed_version.as_deref(),
                pane_cwd.as_deref(),
            );
        }

        let now_ms = ctx.clock.now_ms();
        if is_shell && !core_cmd {
            let mut env = BTreeMap::new();
            if let Some(tool) = &ctx.harness_tool {
                env.insert("OVIS_AGENT_SOCKET".to_string(), tool.socket.clone());
                env.insert("OVIS_AGENT_TOKEN_FILE".to_string(), tool.token_file.clone());
            }
            if let Some(bt) = ctx.browser_tools.as_deref_mut()
                && is_browser_tool_agent(kind)
                && browser_tool_choices(&bt.stored_choices)
                    .get(kind)
                    .map(String::as_str)
                    == Some(BUILT_IN_BROWSER_TOOL)
                && !ctx.remote_machine
                && let Some(grant) = bt.issue_built_in_launch(kind, Some(pane_id), now_ms)?
            {
                bt.hold_built_in_browser_launch(&grant.key);
                env.insert(BROWSER_CDP_ENV_URL.to_string(), grant.launch.url.clone());
                env.insert(
                    BROWSER_CDP_ENV_TOKEN_FILE.to_string(),
                    grant.launch.token_file.clone(),
                );
                browser_grant = Some(grant);
            }

            let effective_args = ctx
                .harness_tool
                .as_ref()
                .and_then(|t| t.args.clone())
                .or(args);

            let Some(shell) = ctx.shell.as_deref_mut() else {
                return Err(LaunchProcessError::LaunchFailed {
                    code: "agent_start_failed".to_string(),
                    message: format!("no shell starter configured for {kind}"),
                });
            };

            let pid = shell.start_shell_agent(kind, pane_id, effective_args.as_deref(), &env)?;

            if let (Some(pid_val), Some(cb)) = (pid, ctx.on_launched_pid.as_deref_mut()) {
                cb(pid_val);
            }
        } else {
            let given = request
                .name
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(str::to_string);

            let launch_args = if let Some(tool) = &ctx.harness_tool {
                tool.args.clone().or(args)
            } else if let Some(bt) = ctx.browser_tools.as_deref_mut() {
                let (configured, grant) = bt.configure_browser_tool(
                    kind,
                    args,
                    options.platform,
                    ctx.remote_machine,
                    pane_id,
                    now_ms,
                )?;
                browser_grant = grant;
                configured
            } else {
                args
            };

            // 9-engine pruning: only `claude` gets Windows inline JSON --settings materialization.
            let start_args = match launch_args {
                None => None,
                Some(ref raw_args) => {
                    if kind == "claude" {
                        let fallback_dir = PathBuf::from(claude_settings_dir(
                            &HashMap::new(),
                            options.home.as_deref().unwrap_or(""),
                        ));
                        let dir = options
                            .settings_dir
                            .as_deref()
                            .unwrap_or(fallback_dir.as_path());
                        Some(claude_agent_start_args(
                            kind,
                            raw_args,
                            options.platform.as_str(),
                            dir,
                        ))
                    } else {
                        Some(raw_args.clone())
                    }
                }
            };

            let aliased = if program.is_none()
                && core_cmd_program.is_none()
                && ctx.capabilities.launcher
                && !ctx.remote_machine
            {
                ctx.aliases.get(kind).cloned()
            } else {
                None
            };

            // 9-engine pruning: only `codex` gets the Codex app-server launcher.
            if aliased.is_none()
                && program.is_none()
                && kind == "codex"
                && ctx.capabilities.launcher
                && !ctx.remote_machine
                && !options.platform.is_win32()
            {
                if probed_version.is_none()
                    && let Some(hub) = ctx.approvals.as_deref_mut()
                {
                    probed_version = hub.probe(kind).and_then(|p| p.version);
                }
                if let Some(codex) = ctx.codex.as_deref_mut() {
                    program =
                        codex.launch(pane_id, start_args.as_deref(), probed_version.as_deref());
                }
            }

            let executable = program.clone().or(core_cmd_program);
            let tool_door = ctx.harness_tool.as_ref().map(|t| ToolDoor {
                socket: t.socket.clone(),
                token_file: t.token_file.clone(),
            });
            let browser_door = browser_door_for(browser_grant.as_ref(), options.platform);

            let shell_deadline = ctx.clock.now_ms().saturating_add(10_000);
            let mut attempt = 1u8;
            loop {
                let name = match &given {
                    Some(n) => n.clone(),
                    None => {
                        let snap = ctx.herdr.session_snapshot()?;
                        let taken: Vec<Option<&str>> =
                            snap.agents.iter().map(|a| a.name.as_deref()).collect();
                        free_agent_name(kind, taken)
                    }
                };
                let start_opts = AgentStartOptions {
                    name,
                    kind: kind.to_string(),
                    pane_id: pane_id.to_string(),
                    args: start_args.clone(),
                    timeout_ms: Some(60_000),
                    program: executable.clone(),
                    agent_program: aliased.clone(),
                    tool_door: tool_door.clone(),
                    browser_door: browser_door.clone(),
                };
                match ctx.herdr.agent_start(start_opts) {
                    Ok(()) => break,
                    Err(err) => {
                        let is_busy = matches!(
                            &err,
                            LaunchProcessError::Herdr { code, .. } if code == "agent_pane_busy"
                        );
                        if is_busy && ctx.clock.now_ms() < shell_deadline {
                            continue;
                        }
                        let is_taken = matches!(
                            &err,
                            LaunchProcessError::Herdr { code, .. } if code == "agent_name_taken"
                        );
                        if given.is_some() || attempt == 3 || !is_taken {
                            return Err(err);
                        }
                        attempt = attempt.saturating_add(1);
                    }
                }
            }
        }

        ctx.launched_agents
            .launched(pane_id, kind, ctx.clock.now_ms());
        if let (Some(grant), Some(bt)) = (&browser_grant, ctx.browser_tools.as_deref_mut()) {
            bt.release_built_in_browser_launch(&grant.key, ctx.clock.now_ms());
        }
        Ok(())
    })();

    match outcome {
        Ok(()) => AgentLaunchResult::started(),
        Err(err) => {
            if let (Some(grant), Some(bt)) = (&browser_grant, ctx.browser_tools.as_deref_mut()) {
                bt.drop_built_in_key(&grant.key);
            }
            if let Some(prog) = &program {
                if request.kind == "codex"
                    && let Some(codex) = ctx.codex.as_deref_mut()
                {
                    codex.abandon(pane_id, prog);
                }
            }
            let fault = match (&err, ctx.failure_worder) {
                (LaunchProcessError::Herdr { .. }, Some(worder)) => worder
                    .word_herdr_failure(&err)
                    .unwrap_or_else(|| err.to_request_fault("agent_start_failed")),
                (_, Some(worder)) => match worder.word_herdr_failure(&err) {
                    Some(worded) => RequestFault::new("agent_start_failed", worded.message),
                    None => err.to_request_fault("agent_start_failed"),
                },
                (_, None) => err.to_request_fault("agent_start_failed"),
            };
            AgentLaunchResult::failed(fault)
        }
    }
}
