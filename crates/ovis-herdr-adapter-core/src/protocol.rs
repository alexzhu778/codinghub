//! Protocol frames and pure helper functions ported from `server/herdr-core/adapter.ts` Part 1.

use std::sync::OnceLock;

use indexmap::IndexMap;
use ovis_herdr_layout::layout_doc::PaneDirection;
use ovis_herdr_layout::snapshot::on_other_machine;
use ovis_herdr_layout::types::{HcTerminal, PlanStep};
use ovis_workspace_readers::shell_agent::{
    cmd_quote, plain_posix_shell, powershell_native_args, shell_command_line, PaneShell,
    PowerShellEdition,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::constants::{
    ALTERNATE_SCREEN, HC_PROMPT_HOOK, MOVE_LABEL, PAINT_CLEAR, PAINT_END, POWERSHELL_SWITCHES,
};
use crate::error::AdapterError;

/// A single JSON-RPC-like request frame received over the herdr adapter socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Map<String, Value>,
}

/// Wire error body returned in a [`Reply::Error`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyError {
    pub code: String,
    pub message: String,
}

/// Reply returned by the adapter for a [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Reply {
    Result { result: Value },
    Error { error: ReplyError },
}

impl Reply {
    /// Creates a success reply wrapping `result`.
    #[must_use]
    pub fn ok(result: Value) -> Self {
        Self::Result { result }
    }

    /// Creates an error reply with `code` and `message`.
    #[must_use]
    pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Error {
            error: ReplyError {
                code: code.into(),
                message: message.into(),
            },
        }
    }
}

/// Snapshot of an ACP child process attached to a terminal pane (`acpChildOf`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpChildInfo {
    pub id: String,
    pub harness: String,
    pub terminal: String,
    pub status: String,
    pub agent_gone: bool,
    pub terminal_ready: bool,
    pub plan: Option<Vec<PlanStep>>,
    pub hold_generation: Option<u64>,
}

/// Read-only registry of ACP child processes keyed by pane ID.
pub trait AcpRegistry {
    /// Returns the ACP child currently associated with `pane_id`, if any.
    fn for_pane(&self, pane_id: &str) -> Option<AcpChildInfo>;
}

/// Shell family into which an agent start command line is typed (`StartShell`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartShell {
    Posix,
    Powershell,
    Pwsh,
    Cmd,
}

/// Parses one JSON line into a [`Request`], returning `None` for malformed frames (`parseRequest`).
#[must_use]
pub fn parse_request(line: &str) -> Option<Request> {
    let frame: Value = serde_json::from_str(line).ok()?;
    let obj = frame.as_object()?;
    let id = obj.get("id")?.as_str()?.to_owned();
    let method = obj.get("method")?.as_str()?.to_owned();
    let params = obj
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Some(Request { id, method, params })
}

/// Extracts a required non-empty pane/target/tab/workspace identifier from `params` (`paneIdOf`).
///
/// For `field == "pane_id"` or `"target"`, rejects terminals belonging to another machine with `missing`.
pub fn pane_id_of(
    params: &Map<String, Value>,
    field: &str,
    missing: &str,
) -> Result<String, AdapterError> {
    let Some(value) = params.get(field).and_then(Value::as_str) else {
        return Err(AdapterError::new(
            "invalid_params",
            format!("{field} is required"),
        ));
    };
    if value.is_empty() {
        return Err(AdapterError::new(
            "invalid_params",
            format!("{field} is required"),
        ));
    }
    if (field == "pane_id" || field == "target") && on_other_machine(value) {
        return Err(AdapterError::new(
            missing,
            format!("pane {value} not found"),
        ));
    }
    Ok(value.to_owned())
}

/// Parses a four-way pane direction string (`paneDirection`).
pub fn pane_direction(value: Option<&Value>) -> Result<PaneDirection, AdapterError> {
    match value.and_then(Value::as_str) {
        Some("left") => Ok(PaneDirection::Left),
        Some("right") => Ok(PaneDirection::Right),
        Some("up") => Ok(PaneDirection::Up),
        Some("down") => Ok(PaneDirection::Down),
        _ => Err(AdapterError::new(
            "invalid_params",
            "direction must be left, right, up or down",
        )),
    }
}

/// Extracts `{ "ovis.move": move }` when `params["move"]` is a non-empty string (`moveLabel`).
#[must_use]
pub fn move_label(params: &Map<String, Value>) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    if let Some(m) = params.get("move").and_then(Value::as_str) {
        if !m.is_empty() {
            out.insert(MOVE_LABEL.to_owned(), m.to_owned());
        }
    }
    out
}

/// Extracts an optional non-empty label for a new workspace or tab (`shellName`).
#[must_use]
pub fn shell_name(params: &Map<String, Value>) -> Option<String> {
    params
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Extracts an optional `cwd` string from `params` (`cwdOf`).
#[must_use]
pub fn cwd_of(params: &Map<String, Value>) -> Option<String> {
    params
        .get("cwd")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

/// Extracts string entries from `params["env"]` when it is a JSON object (`envOf`).
#[must_use]
pub fn env_of(params: &Map<String, Value>) -> Option<IndexMap<String, String>> {
    let obj = params.get("env").and_then(Value::as_object)?;
    let mut out = IndexMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_owned());
        }
    }
    Some(out)
}

/// Normalizes a Windows program path to its lowercase base name without `.exe` (`windowsProgram`).
#[must_use]
pub fn windows_program(program: &str) -> String {
    let base = program.rsplit(['\\', '/']).next().unwrap_or("");
    let lower = base.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn cmd_switch_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)/[ckrv]").ok()).as_ref()
}

fn ps_command_flag_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^-(?:command|c)$").ok())
        .as_ref()
}

/// Identifies whether `argv` on `platform` is an interactive shell that can accept a typed start line
/// (`startShellOf`).
#[must_use]
pub fn start_shell_of<S: AsRef<str>>(argv: &[S], platform: &str) -> Option<StartShell> {
    if platform != "win32" {
        return if plain_posix_shell(argv) {
            Some(StartShell::Posix)
        } else {
            None
        };
    }
    let first = argv.first().map_or("", AsRef::as_ref);
    let name = windows_program(first);
    let args = if argv.len() > 1 { &argv[1..] } else { &[] };
    if name == "cmd" {
        let ok = args
            .iter()
            .all(|arg| !cmd_switch_re().is_some_and(|re| re.is_match(arg.as_ref())));
        return if ok { Some(StartShell::Cmd) } else { None };
    }
    let edition = match name.as_str() {
        "powershell" => StartShell::Powershell,
        "pwsh" => StartShell::Pwsh,
        _ => return None,
    };
    let hooked = args.len() >= 2
        && ps_command_flag_re().is_some_and(|re| re.is_match(args[args.len() - 2].as_ref()))
        && args[args.len() - 1].as_ref().starts_with(HC_PROMPT_HOOK);
    let check_slice = if hooked {
        &args[..args.len() - 2]
    } else {
        args
    };
    let ok = check_slice
        .iter()
        .all(|arg| POWERSHELL_SWITCHES.contains(&arg.as_ref().to_lowercase().as_str()));
    if ok {
        Some(edition)
    } else {
        None
    }
}

/// Builds the typed command line that launches `command` with `args` in `shell` (`startLine`).
pub fn start_line(shell: StartShell, command: &str, args: &[&str]) -> Result<String, AdapterError> {
    match shell {
        StartShell::Posix => {
            let line = shell_command_line(PaneShell::Posix, command, args)
                .map_err(|err| AdapterError::new("invalid_params", err.to_string()))?;
            Ok(format!("\u{0015}{line}\r"))
        }
        StartShell::Cmd => {
            let mut parts = Vec::with_capacity(args.len() + 1);
            parts.push(command.to_owned());
            for arg in args {
                let quoted = cmd_quote(arg)
                    .map_err(|err| AdapterError::new("invalid_params", err.to_string()))?;
                parts.push(quoted);
            }
            Ok(format!("{}\r", parts.join(" ")))
        }
        StartShell::Powershell | StartShell::Pwsh => {
            let edition = match shell {
                StartShell::Powershell => PowerShellEdition::Powershell,
                StartShell::Pwsh => PowerShellEdition::Pwsh,
                _ => PowerShellEdition::Powershell,
            };
            let native = powershell_native_args(edition, args)
                .map_err(|err| AdapterError::new("invalid_params", err.to_string()))?;
            let refs: Vec<&str> = native.iter().map(String::as_str).collect();
            let line = shell_command_line(PaneShell::Powershell, command, &refs)
                .map_err(|err| AdapterError::new("invalid_params", err.to_string()))?;
            Ok(format!("{line}\r"))
        }
    }
}

/// Byte offset immediately after `ALTERNATE_SCREEN` inside a first paint, or `None` if on main screen
/// (`alternateScreenAt`).
#[must_use]
pub fn alternate_screen_at(paint: &str) -> Option<usize> {
    let end = paint.find(PAINT_END)?;
    let cleared = paint.find(PAINT_CLEAR)?;
    let rel = paint[cleared..].find(ALTERNATE_SCREEN)?;
    let at = cleared + rel;
    if at > end {
        None
    } else {
        Some(at + ALTERNATE_SCREEN.len())
    }
}

fn escape_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[PX\^_][^\x1b]*\x1b\\|[ -/]*[0-~])").ok()
    })
    .as_ref()
}

fn sgr_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\[[0-9;:]*m$").ok())
        .as_ref()
}

fn sgr_find_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;:]*m").ok())
        .as_ref()
}

fn strip_non_sgr(part: &str) -> String {
    let cleaned = match (escape_re(), sgr_re()) {
        (Some(esc), Some(sgr)) => esc
            .replace_all(part, |caps: &regex::Captures<'_>| {
                let seq = caps.get(0).map_or("", |m| m.as_str());
                if sgr.is_match(seq) {
                    seq.to_owned()
                } else {
                    String::new()
                }
            })
            .into_owned(),
        _ => part.to_owned(),
    };
    cleaned.replace("\r\n", "\n").replace('\r', "")
}

/// Strips trailing plain (uncolored) spaces from a line while preserving SGR sequences and colored
/// trailing spaces (`withoutPlainTrailingSpaces`).
#[must_use]
pub fn without_plain_trailing_spaces(line: &str) -> String {
    let mut pieces: Vec<String> = Vec::new();
    if let Some(re) = sgr_find_re() {
        let mut last = 0usize;
        for m in re.find_iter(line) {
            pieces.push(line[last..m.start()].to_owned());
            pieces.push(m.as_str().to_owned());
            last = m.end();
        }
        pieces.push(line[last..].to_owned());
    } else {
        pieces.push(line.to_owned());
    }

    let mut fg = false;
    let mut bg = false;
    let mut colored: Vec<bool> = Vec::with_capacity(pieces.len());
    for piece in &pieces {
        if !piece.starts_with('\u{001b}') {
            colored.push(fg || bg);
            continue;
        }
        // SGR sequence is `\x1b[<params>m`, ASCII bytes only.
        let inner = if piece.len() >= 3 && piece.is_char_boundary(2) {
            &piece[2..piece.len() - 1]
        } else {
            ""
        };
        let codes: Vec<Option<u32>> = inner
            .split([';', ':'])
            .map(|code| {
                if code.is_empty() {
                    Some(0)
                } else {
                    code.parse::<u32>().ok()
                }
            })
            .collect();
        let mut index = 0usize;
        while index < codes.len() {
            match codes[index] {
                Some(0) => {
                    fg = false;
                    bg = false;
                }
                Some(39) => fg = false,
                Some(49) => bg = false,
                Some(38) => {
                    fg = true;
                    match codes.get(index + 1).copied().flatten() {
                        Some(5) => index += 2,
                        Some(2) => index += 4,
                        _ => {}
                    }
                }
                Some(48) => {
                    bg = true;
                    match codes.get(index + 1).copied().flatten() {
                        Some(5) => index += 2,
                        Some(2) => index += 4,
                        _ => {}
                    }
                }
                Some(30..=37 | 90..=97) => fg = true,
                Some(40..=47 | 100..=107) => bg = true,
                _ => {}
            }
            index += 1;
        }
        colored.push(false);
    }

    for index in (0..pieces.len()).rev() {
        if pieces[index].starts_with('\u{001b}') {
            continue;
        }
        if colored[index] {
            break;
        }
        let kept = pieces[index].trim_end_matches(' ').to_owned();
        let non_empty = !kept.is_empty();
        pieces[index] = kept;
        if non_empty {
            break;
        }
    }

    pieces.concat()
}

/// Extracts the visible screen with SGR colors from a watch-only attach first paint (`paintedScreen`).
#[must_use]
pub fn painted_screen(paint: &str, rows: usize) -> Option<String> {
    let end = paint.find(PAINT_END)?;
    let parts: Vec<&str> = paint[..end].split(PAINT_CLEAR).collect();
    if parts.len() < 2 {
        return None;
    }

    let painted: Vec<String> = if let Some(alternate) = alternate_screen_at(paint) {
        strip_non_sgr(&paint[alternate..end])
            .split('\n')
            .map(ToOwned::to_owned)
            .collect()
    } else {
        if parts.len() > 3 {
            return None;
        }
        let pushed = "\n".repeat(rows + 1);
        let history = if parts.len() == 3 {
            strip_non_sgr(parts[1])
        } else {
            String::new()
        };
        if !history.is_empty() && !history.ends_with(&pushed) {
            return None;
        }
        let mut combined: Vec<String> = Vec::new();
        if !history.is_empty() {
            let trimmed_history = &history[..history.len() - pushed.len()];
            combined.extend(trimmed_history.split('\n').map(ToOwned::to_owned));
        }
        let screen_part = parts.last().copied().unwrap_or("");
        combined.extend(
            strip_non_sgr(screen_part)
                .split('\n')
                .map(ToOwned::to_owned),
        );
        combined
    };

    let mut lines: Vec<String> = painted
        .iter()
        .map(|line| without_plain_trailing_spaces(line))
        .collect();
    while let Some(last) = lines.last() {
        let stripped = match sgr_find_re() {
            Some(re) => re.replace_all(last, "").into_owned(),
            None => last.clone(),
        };
        if stripped.is_empty() {
            lines.pop();
        } else {
            break;
        }
    }

    // Match JS `lines.slice(-rows)`: when `rows == 0`, JS `-0 === 0` so all lines are kept.
    let slice = if rows == 0 || lines.len() <= rows {
        &lines[..]
    } else {
        &lines[lines.len() - rows..]
    };
    Some(slice.join("\n"))
}

/// Resolves the live ACP child associated with `terminal`, verifying its `ovis.acp` label matches
/// (`acpChildOf`).
#[must_use]
pub fn acp_child_of(
    terminal: &HcTerminal,
    registry: Option<&dyn AcpRegistry>,
) -> Option<AcpChildInfo> {
    let label_id = terminal
        .labels
        .as_ref()
        .and_then(|labels| labels.get("ovis.acp"))
        .filter(|id| !id.is_empty())?;
    let child = registry?.for_pane(&terminal.address)?;
    if child.id == *label_id {
        Some(child)
    } else {
        None
    }
}
