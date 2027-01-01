use std::sync::OnceLock;

use js_blank::js_trim;
use ovis_approvals_ext::codex_status::ServedStatus;
use ovis_herdr_client::client::HerdrError;
use ovis_herdr_core_proto::pipe::Platform;
use ovis_opencode_core::opencode::opencode_session_on_screen;
use ovis_opencode_runtime::service::{OpenCodeServiceConfig, opencode_permissions_read};
use ovis_outcome::outcome::CommandSend;
use ovis_outcome::protocol::{CommandSource, SlashCommand};
use ovis_pane_state::HerdrPane;
use ovis_skills_scanner::opencode::open_code_tui_command;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::{ConvAuxError, Result};

const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// A command that a data route can carry (supported engines: `opencode` and `codex`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CommandDataRoute {
    #[serde(rename = "compact")]
    OpenCodeCompact,
    #[serde(rename = "command")]
    OpenCodeCommand { name: String, text: String },
    #[serde(rename = "plan")]
    CodexPlan,
}

/// Result of sending a command over a data route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSent {
    pub at: u64,
    pub ran: bool,
}

/// Outcome of a low-level Codex `servedPlan` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServedPlanOutcome {
    Sent,
    Unsent,
    Unknown,
}

/// Outcome of a low-level OpenCode HTTP command/compact call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenCodeCallOutcome {
    Status(u16),
    Unsent,
    Unknown,
}

/// Verified OpenCode pane service binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundOpenCodeService {
    pub version: String,
    pub session_id: String,
    pub config: OpenCodeServiceConfig,
}

/// Outcome of a low-level Codex `servedTurn` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServedTurnOutcome {
    Started { turn_token: u64 },
    Running { turn_token: u64 },
    Unsent,
    Unknown,
}

/// Result of sending plain chat text to Codex via its server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "turn", rename_all = "lowercase")]
pub enum CodexTextSent {
    Started { at: u64, turn_token: u64 },
    Running { turn_token: u64 },
}

/// Injectable backend for [`send_command_as_data`] and [`send_codex_text_as_data`].
pub trait CommandDataBackend {
    fn platform(&self) -> Platform {
        Platform::current()
    }
    fn now_ms(&self) -> u64;
    fn pane_get(&mut self, pane_id: &str) -> Result<HerdrPane>;
    fn served_status(&self, pane_id: &str) -> Option<ServedStatus>;
    fn served_plan(
        &mut self,
        pane_id: &str,
        thread_id: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> ServedPlanOutcome;
    fn served_turn(
        &mut self,
        pane_id: &str,
        thread_id: &str,
        text: &str,
        client_id: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> ServedTurnOutcome;
    fn opencode_pane_service(&mut self, pane: &HerdrPane) -> Option<BoundOpenCodeService>;
    fn compact_opencode_session(
        &mut self,
        config: &OpenCodeServiceConfig,
        session_id: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> OpenCodeCallOutcome;
    fn run_opencode_command(
        &mut self,
        config: &OpenCodeServiceConfig,
        session_id: &str,
        name: &str,
        text: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> OpenCodeCallOutcome;
}

fn codex_plan_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"^/plan{JS_WS_CLASS}*$")).ok())
        .as_ref()
}

fn at_skill_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r"(?:^|{ws})@[^\t\n\x0B\x0C\r \u{{00A0}}\u{{1680}}\u{{2000}}-\u{{200A}}\u{{2028}}\u{{2029}}\u{{202F}}\u{{205F}}\u{{3000}}\u{{FEFF}}]",
            ws = JS_WS_CLASS
        );
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

fn opencode_slash_head_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r"^/([^\t\n\x0B\x0C\r \u{{00A0}}\u{{1680}}\u{{2000}}-\u{{200A}}\u{{2028}}\u{{2029}}\u{{202F}}\u{{205F}}\u{{3000}}\u{{FEFF}}]+)(?:{ws}([\s\S]*))?$",
            ws = JS_WS_CLASS
        );
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

/// Returns the data route for a single-invocation chat send, or `None` to type it into the terminal.
#[must_use]
pub fn command_data_route(command: &CommandSend, text: &str) -> Option<CommandDataRoute> {
    if !matches!(command.agent.as_str(), "codex" | "opencode") || command.invocations.len() != 1 {
        return None;
    }
    let inv = &command.invocations[0];
    if command.agent == "codex" {
        return if codex_plan_re().is_some_and(|re| re.is_match(text)) && inv.name == "plan" {
            Some(CommandDataRoute::CodexPlan)
        } else {
            None
        };
    }
    // opencode: an @skill rides with the typed text where the TUI attaches it
    if at_skill_re().is_some_and(|re| re.is_match(text)) {
        return None;
    }
    let caps = opencode_slash_head_re()?.captures(text)?;
    let name = caps.get(1)?.as_str();
    if name != inv.name {
        return None;
    }
    let argument = caps.get(2).map_or("", |m| m.as_str());
    if name == "compact" {
        return if js_trim(argument).is_empty() {
            Some(CommandDataRoute::OpenCodeCompact)
        } else {
            None
        };
    }
    if open_code_tui_command(name) {
        None
    } else {
        Some(CommandDataRoute::OpenCodeCommand {
            name: name.to_string(),
            text: argument.to_string(),
        })
    }
}

/// Unhides Codex's built-in `/plan` command in the chat palette when the pane serves commands as data.
#[must_use]
pub fn with_data_routes(
    agent: Option<&str>,
    serves_commands: bool,
    commands: Vec<SlashCommand>,
) -> Vec<SlashCommand> {
    if agent != Some("codex") || !serves_commands {
        return commands;
    }
    commands
        .into_iter()
        .map(|mut cmd| {
            if cmd.chat_palette_hidden == Some(true)
                && cmd.source == CommandSource::Builtin
                && cmd.name == "plan"
            {
                cmd.chat_palette_hidden = None;
            }
            cmd
        })
        .collect()
}

/// Returns whether herdr reports a Codex session in `pane` that disagrees with `thread_id`.
#[must_use]
pub fn codex_disagrees(pane: &HerdrPane, thread_id: &str) -> bool {
    let Some(ref session) = pane.agent_session else {
        return false;
    };
    if session.agent != "codex" || session.value.is_empty() {
        return false;
    }
    if session.kind == "id" {
        session.value != thread_id
    } else {
        !(session.kind == "path" && session.value.ends_with(&format!("-{thread_id}.jsonl")))
    }
}

/// Sends a routed command through the pane's own agent session.
///
/// Returns `Ok(None)` when nothing reached the agent (the caller falls back to typing it).
/// Returns `Err(...)` when the request may have run without an answer or ran and failed.
pub fn send_command_as_data(
    pane: &HerdrPane,
    route: &CommandDataRoute,
    may_write: &mut dyn FnMut() -> bool,
    backend: &mut dyn CommandDataBackend,
) -> Result<Option<DataSent>> {
    match route {
        CommandDataRoute::CodexPlan => {
            let Some(thread_id) = backend.served_status(&pane.pane_id).map(|s| s.thread_id) else {
                return Ok(None);
            };
            if codex_disagrees(pane, &thread_id) {
                return Ok(None);
            }
            let fresh = backend.pane_get(&pane.pane_id)?;
            if codex_disagrees(&fresh, &thread_id) {
                return Ok(None);
            }
            let at = backend.now_ms();
            match backend.served_plan(&pane.pane_id, &thread_id, may_write) {
                ServedPlanOutcome::Unsent => Ok(None),
                ServedPlanOutcome::Unknown => Err(ConvAuxError::from(HerdrError::new(
                    "timeout",
                    "Codex did not answer the command sent to its server; check the terminal before sending it again",
                ))),
                ServedPlanOutcome::Sent => Ok(Some(DataSent { at, ran: true })),
            }
        }
        CommandDataRoute::OpenCodeCompact | CommandDataRoute::OpenCodeCommand { .. } => {
            if backend.platform().is_win32() {
                return Ok(None);
            }
            let Some(bound) = backend.opencode_pane_service(pane) else {
                return Ok(None);
            };
            if !opencode_permissions_read(&bound.version)
                || opencode_session_on_screen(pane).as_deref() != Some(bound.session_id.as_str())
            {
                return Ok(None);
            }
            let fresh = backend.pane_get(&pane.pane_id)?;
            if opencode_session_on_screen(&fresh).as_deref() != Some(bound.session_id.as_str()) {
                return Ok(None);
            }
            let at = backend.now_ms();
            let outcome = match route {
                CommandDataRoute::OpenCodeCompact => {
                    backend.compact_opencode_session(&bound.config, &bound.session_id, may_write)
                }
                CommandDataRoute::OpenCodeCommand { name, text } => backend.run_opencode_command(
                    &bound.config,
                    &bound.session_id,
                    name,
                    text,
                    may_write,
                ),
                CommandDataRoute::CodexPlan => return Ok(None),
            };
            match outcome {
                OpenCodeCallOutcome::Unsent => Ok(None),
                OpenCodeCallOutcome::Unknown => Err(ConvAuxError::from(HerdrError::new(
                    "timeout",
                    "OpenCode did not answer the command sent to its session; check the terminal before sending it again",
                ))),
                OpenCodeCallOutcome::Status(status) if (400..500).contains(&status) => Ok(None),
                OpenCodeCallOutcome::Status(status) if !(200..300).contains(&status) => {
                    let cmd_label = match route {
                        CommandDataRoute::OpenCodeCompact => "/compact".to_string(),
                        CommandDataRoute::OpenCodeCommand { name, .. } => format!("/{name}"),
                        CommandDataRoute::CodexPlan => "/plan".to_string(),
                    };
                    Err(ConvAuxError::from(HerdrError::new(
                        "command_failed",
                        format!("OpenCode could not run {cmd_label} (HTTP {status})"),
                    )))
                }
                OpenCodeCallOutcome::Status(_) => Ok(Some(DataSent {
                    at,
                    ran: matches!(route, CommandDataRoute::OpenCodeCommand { .. }),
                })),
            }
        }
    }
}

/// Sends a plain chat message for a Codex pane through its server as a new turn.
pub fn send_codex_text_as_data(
    pane: &HerdrPane,
    text: &str,
    client_id: &str,
    may_write: &mut dyn FnMut() -> bool,
    backend: &mut dyn CommandDataBackend,
) -> Result<Option<CodexTextSent>> {
    let Some(thread_id) = backend.served_status(&pane.pane_id).map(|s| s.thread_id) else {
        return Ok(None);
    };
    if codex_disagrees(pane, &thread_id) {
        return Ok(None);
    }
    let fresh = backend.pane_get(&pane.pane_id)?;
    if fresh.agent.as_deref() != Some("codex") || codex_disagrees(&fresh, &thread_id) {
        return Ok(None);
    }
    let at = backend.now_ms();
    match backend.served_turn(&pane.pane_id, &thread_id, text, client_id, may_write) {
        ServedTurnOutcome::Unsent => Ok(None),
        ServedTurnOutcome::Unknown => Err(ConvAuxError::from(HerdrError::new(
            "submit_changed",
            "The message went to Codex's server, which did not confirm it. Check the terminal before sending again.",
        ))),
        ServedTurnOutcome::Started { turn_token } => {
            Ok(Some(CodexTextSent::Started { at, turn_token }))
        }
        ServedTurnOutcome::Running { turn_token } => {
            Ok(Some(CodexTextSent::Running { turn_token }))
        }
    }
}
