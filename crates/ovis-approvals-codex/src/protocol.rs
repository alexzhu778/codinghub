//! Pure protocol helpers ported 1:1 from `server/approvals/codex.ts`.
//!
//! Includes version gating (`supports_codex_server`), POSIX shell unwrapping
//! (`shell_script`), approval card formatting (`codex_card`), answer payload
//! construction (`codex_answer`), whitelist label matching (`codex_decision`),
//! argument splitting (`server_args`, `codex_resume_argv`), and launcher script
//! rendering (`launcher_script`).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use js_blank::{is_js_blank, js_trim_end};
use ovis_approvals_ext::types::meets_min_version;
use ovis_approvals_hub::{ApprovalDecision, ApprovalRequest, ApprovalSource, SimpleApprovalSource};
use ovis_launch_process_utils::codex_executable::codex_args_at;
use ovis_workspace_readers::shell_agent::{shell_command_line, PaneShell};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::CodexApprovalsError;

/// Inclusive lower bound of Codex versions measured on their own app server (`shared/agents/codex.json`).
pub const MEASURED_FROM: &str = "0.169.0";
/// Exclusive upper bound of Codex versions measured on their own app server (`shared/agents/codex.json`).
pub const MEASURED_BELOW: &str = "0.175.0";

/// How long the server may take to come up before Ovis stops waiting for it (ms).
pub const CONNECT_MS: u64 = 30_000;
/// How long a command sent as data waits for the server's answer before counting as unknown (ms).
pub const COMMAND_MS: u64 = 5_000;
/// How often a socket that is present but not yet listening is re-checked (ms).
pub const SOCKET_LOOK_MS: u64 = 50;
/// Maximum ended turns of a pane's own thread remembered.
pub const COMPLETED_KEPT: usize = 32;
/// Maximum `model/list` pages read per connection.
pub const MODEL_PAGES: usize = 8;
/// Maximum answered questions kept per pane.
pub const DONE_KEPT: usize = 16;
/// Window (ms) for which answered questions are returned by `served_answered`.
pub const DONE_MS: i64 = 10_000;

/// Socket filename inside each launch folder.
pub const SOCKET_NAME: &str = "codex.sock";
/// Prefix for temporary launch folders created by `CodexServers::launch`.
pub const LAUNCH_PREFIX: &str = "ovis-codex-";

/// Approval JSON-RPC methods handled by Ovis cards.
pub const APPROVAL_METHODS: [&str; 3] = [
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "item/permissions/requestApproval",
];

/// Flags forwarded to both `codex app-server` and the TUI.
const SHARED_FLAGS: [&str; 4] = ["-c", "--config", "--enable", "--disable"];
/// TUI-only value flags accepted by the launcher.
const TUI_FLAGS: [&str; 6] = [
    "-m",
    "--model",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
];
/// Flags `codex resume` uses to pick a session besides a thread ID.
const RESUME_PICKS: [&str; 3] = ["--last", "--all", "--include-non-interactive"];

fn compile_static_regex(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

fn version_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"\d+\.\d+(?:\.\d+)?"))
        .as_ref()
}

fn user_agent_version_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"/(\d+\.\d+\.\d+)"))
        .as_ref()
}

fn shell_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"^(?:/(?:usr/)?bin/)?(?:bash|zsh|sh)$"))
        .as_ref()
}

fn thread_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_static_regex(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
    })
    .as_ref()
}

fn plain_path_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"^[A-Za-z0-9._/-]{1,100}$"))
        .as_ref()
}

fn yes_proceed_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"^Yes, proceed\b"))
        .as_ref()
}

fn yes_grant_turn_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"^Yes, grant these permissions for this turn\b"))
        .as_ref()
}

fn no_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_static_regex(r"^No\b")).as_ref()
}

/// Extracts the first dotted numeric version (`\d+\.\d+(?:\.\d+)?`) from `output`,
/// matching `shared/agent-catalog.ts::parseVersion(output, "numeric")`.
#[must_use]
pub fn parse_version(output: &str) -> Option<String> {
    version_re()?.find(output).map(|m| m.as_str().to_owned())
}

/// Extracts the `x.y.z` version after `/` in an app-server `initialize` `userAgent`.
#[must_use]
pub fn parse_user_agent_version(user_agent: &str) -> Option<String> {
    user_agent_version_re()?
        .captures(user_agent)?
        .get(1)
        .map(|m| m.as_str().to_owned())
}

/// Returns `true` if `version` is within the measured Codex app-server range
/// (`>= 0.169.0` and `< 0.175.0`).
#[must_use]
pub fn supports_codex_server(version: &str) -> bool {
    let Some(numeric) = parse_version(version) else {
        return false;
    };
    meets_min_version(&numeric, MEASURED_FROM) && !meets_min_version(&numeric, MEASURED_BELOW)
}

/// Formats the warning message logged once per unmeasured Codex version.
#[must_use]
pub fn outside_version_warning(version: &str) -> String {
    format!(
        "codex server: Codex {version} is outside the versions measured ({MEASURED_FROM} and later, below {MEASURED_BELOW}); its approvals and turn ends are read from the screen"
    )
}

/// Returns `true` if `path` is a plain Unix path accepted by both `unix://` and `ws+unix://`
/// and within the 100-byte socket path ceiling.
#[must_use]
pub fn is_plain_path(path: &str) -> bool {
    plain_path_re().is_some_and(|re| re.is_match(path))
}

/// Returns `true` if `method` is one of the supported Codex approval JSON-RPC methods.
#[must_use]
pub fn is_approval_method(method: &str) -> bool {
    APPROVAL_METHODS.contains(&method)
}

/// Returns the untrimmed string if `value` is a non-blank string under JS whitespace rules.
#[must_use]
pub(crate) fn non_blank_str(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    (!is_js_blank(s)).then(|| s.to_owned())
}

/// Splits a POSIX shell command line as `sh` splits words (quotes, backslashes, ASCII spaces/tabs/newlines),
/// or returns `None` for unclosed quotes or any construct that would expand/redirect.
#[must_use]
pub fn shell_words(line: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut at = 0usize;

    while at < len {
        let ch = chars[at];
        if ch == '\'' {
            let mut end = None;
            let mut probe = at + 1;
            while probe < len {
                if chars[probe] == '\'' {
                    end = Some(probe);
                    break;
                }
                probe += 1;
            }
            let end_idx = end?;
            let buf = word.get_or_insert_with(String::new);
            for &c in &chars[(at + 1)..end_idx] {
                buf.push(c);
            }
            at = end_idx;
        } else if ch == '"' {
            let mut inner = String::new();
            at += 1;
            while at < len && chars[at] != '"' {
                if chars[at] == '\\' && at + 1 < len && chars[at + 1] == '\n' {
                    at += 1;
                } else if chars[at] == '\\'
                    && at + 1 < len
                    && matches!(chars[at + 1], '$' | '`' | '"' | '\\')
                {
                    at += 1;
                    inner.push(chars[at]);
                } else if chars[at] == '$' || chars[at] == '`' {
                    return None;
                } else {
                    inner.push(chars[at]);
                }
                at += 1;
            }
            if at >= len {
                return None;
            }
            let buf = word.get_or_insert_with(String::new);
            buf.push_str(&inner);
        } else if ch == '\\' {
            if at + 1 >= len {
                return None;
            }
            if chars[at + 1] == '\n' {
                at += 1;
            } else {
                at += 1;
                let buf = word.get_or_insert_with(String::new);
                buf.push(chars[at]);
            }
        } else if ch == ' ' || ch == '\t' || ch == '\n' {
            if let Some(w) = word.take() {
                words.push(w);
            }
        } else if matches!(
            ch,
            '$' | '`'
                | ';'
                | '&'
                | '|'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '*'
                | '?'
                | '['
                | ']'
                | '~'
                | '#'
        ) {
            return None;
        } else {
            let buf = word.get_or_insert_with(String::new);
            buf.push(ch);
        }
        at += 1;
    }

    if let Some(w) = word {
        words.push(w);
    }
    Some(words)
}

/// Returns the inner script of a `/bin/bash -lc '<script>'` (or `zsh`/`sh`, `-c`/`-lc`) command,
/// or `command` unchanged for any other form.
#[must_use]
pub fn shell_script(command: &str) -> String {
    if let Some(words) = shell_words(command) {
        if words.len() == 3
            && shell_re().is_some_and(|re| re.is_match(&words[0]))
            && (words[1] == "-lc" || words[1] == "-c")
        {
            return words[2].clone();
        }
    }
    command.to_owned()
}

/// A file change Codex announced in `item/started`, used to format its approval card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: String,
    pub diff: String,
    #[serde(rename = "movePath", skip_serializing_if = "Option::is_none")]
    pub move_path: Option<String>,
}

/// Formats a Codex permissions profile into display lines, or returns `None` if it contains
/// unrecognized or non-displayable permission entries.
#[must_use]
pub fn permission_lines(permissions: &Value) -> Option<Vec<String>> {
    let obj = permissions.as_object()?;
    let mut lines = Vec::new();
    if let Some(network) = obj.get("network").and_then(Value::as_object) {
        if network.get("enabled") == Some(&Value::Bool(true)) {
            lines.push("network: on".to_owned());
        }
    }
    if let Some(files) = obj.get("fileSystem").and_then(Value::as_object) {
        for access in ["read", "write"] {
            if let Some(paths) = files.get(access).and_then(Value::as_array) {
                if !paths.is_empty() && paths.iter().all(|p| p.is_string()) {
                    let joined: Vec<&str> = paths.iter().filter_map(Value::as_str).collect();
                    lines.push(format!("{access}: {}", joined.join(", ")));
                }
            }
        }
        if let Some(entries) = files.get("entries").and_then(Value::as_array) {
            if !entries.is_empty() {
                return None;
            }
        }
    }
    Some(lines)
}

/// Builds the [`ApprovalRequest`] card for a Codex approval JSON-RPC request,
/// or returns `None` for requests left to the TUI and screen reader.
#[must_use]
pub fn codex_card(
    method: &str,
    params: &Value,
    changes: Option<&HashMap<String, Vec<FileChange>>>,
) -> Option<ApprovalRequest> {
    let map = params.as_object()?;
    let reason = non_blank_str(map.get("reason"));
    match method {
        "item/commandExecution/requestApproval" => {
            let command = non_blank_str(map.get("command"))?;
            if let Some(kind) = map.get("kind") {
                if kind.as_str() != Some("command") {
                    return None;
                }
            }
            if let Some(net_ctx) = map.get("networkApprovalContext") {
                if !net_ctx.is_null() {
                    return None;
                }
            }
            let extra = match map.get("additionalPermissions") {
                None | Some(Value::Null) => Vec::new(),
                Some(perms) => permission_lines(perms)?,
            };
            let mut parts: Vec<String> = Vec::new();
            if let Some(r) = reason {
                parts.push(r);
            }
            if let Some(cwd) = map.get("cwd").and_then(Value::as_str) {
                parts.push(format!("in {cwd}"));
            }
            if let Some(env_id) = map.get("environmentId").and_then(Value::as_str) {
                if env_id != "local" {
                    parts.push(format!("environment: {env_id}"));
                }
            }
            for line in extra {
                parts.push(format!("with {line}"));
            }
            let description = if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            };
            Some(ApprovalRequest {
                command: shell_script(&command),
                description,
                subject: None,
                dialog: Some("command".to_owned()),
                question: None,
                input: None,
            })
        }
        "item/fileChange/requestApproval" => {
            let item_id = map.get("itemId").and_then(Value::as_str)?;
            let edits = changes?.get(item_id)?;
            if edits.is_empty() {
                return None;
            }
            let formatted: Vec<String> = edits
                .iter()
                .map(|edit| {
                    let move_part = match edit.move_path.as_deref() {
                        Some(mp) => format!(" -> {mp}"),
                        None => String::new(),
                    };
                    let raw = format!("{} {}{}\n{}", edit.kind, edit.path, move_part, edit.diff);
                    js_trim_end(&raw).to_owned()
                })
                .collect();
            Some(ApprovalRequest {
                command: formatted.join("\n"),
                description: reason,
                subject: None,
                dialog: Some("edit".to_owned()),
                question: None,
                input: None,
            })
        }
        "item/permissions/requestApproval" => {
            let lines = permission_lines(map.get("permissions")?)?;
            if lines.is_empty() {
                return None;
            }
            Some(ApprovalRequest {
                command: lines.join("\n"),
                description: reason,
                subject: None,
                dialog: Some("grant".to_owned()),
                question: None,
                input: None,
            })
        }
        _ => None,
    }
}

/// Builds the JSON-RPC `result` object Codex accepts for `method` given `decision`,
/// or returns `None` for unsupported methods.
#[must_use]
pub fn codex_answer(
    method: &str,
    params: &Value,
    decision: ApprovalDecision,
) -> Option<Map<String, Value>> {
    let empty = Map::new();
    let input = params.as_object().unwrap_or(&empty);
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            let choice = match decision {
                ApprovalDecision::Allow => "accept",
                ApprovalDecision::Deny => {
                    let offered = input.get("availableDecisions").and_then(Value::as_array);
                    match offered {
                        Some(list)
                            if !list.iter().any(|v| v.as_str() == Some("cancel"))
                                && list.iter().any(|v| v.as_str() == Some("decline")) =>
                        {
                            "decline"
                        }
                        _ => "cancel",
                    }
                }
            };
            let mut result = Map::new();
            result.insert("decision".to_owned(), json!(choice));
            Some(result)
        }
        "item/permissions/requestApproval" => {
            let mut granted = Map::new();
            if decision == ApprovalDecision::Allow {
                if let Some(asked) = input.get("permissions").and_then(Value::as_object) {
                    for (k, v) in asked {
                        if !v.is_null() {
                            granted.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            let mut result = Map::new();
            result.insert("permissions".to_owned(), Value::Object(granted));
            result.insert("scope".to_owned(), json!("turn"));
            Some(result)
        }
        _ => None,
    }
}

/// Strict checked variant of [`codex_answer`] that returns [`CodexApprovalsError::UnsupportedMethod`]
/// instead of silently dropping an unknown method.
pub fn codex_answer_checked(
    method: &str,
    params: &Value,
    decision: ApprovalDecision,
) -> Result<Map<String, Value>, CodexApprovalsError> {
    codex_answer(method, params, decision)
        .ok_or_else(|| CodexApprovalsError::UnsupportedMethod(method.to_owned()))
}

/// Whitelist decision parser for Codex 0.171.0 dialog labels.
///
/// Only `Yes, proceed\b` and `Yes, grant these permissions for this turn\b` map to `Allow`,
/// and `No\b` maps to `Deny`. All other options return `None` so they stay on the TUI.
#[must_use]
pub fn codex_decision(label: &str) -> Option<ApprovalDecision> {
    if yes_proceed_re().is_some_and(|re| re.is_match(label))
        || yes_grant_turn_re().is_some_and(|re| re.is_match(label))
    {
        Some(ApprovalDecision::Allow)
    } else if no_re().is_some_and(|re| re.is_match(label)) {
        Some(ApprovalDecision::Deny)
    } else {
        None
    }
}

/// Strict checked variant of [`codex_decision`] that returns [`CodexApprovalsError::InvalidDecision`]
/// when `label` does not match the Codex whitelist.
pub fn codex_decision_checked(label: &str) -> Result<ApprovalDecision, CodexApprovalsError> {
    codex_decision(label).ok_or_else(|| CodexApprovalsError::InvalidDecision(label.to_owned()))
}

/// Returns the [`ApprovalSource`] used when holding Codex approvals in [`ovis_approvals_hub::ApprovalHub`].
#[must_use]
pub fn codex_approval_source() -> Arc<dyn ApprovalSource> {
    Arc::new(SimpleApprovalSource::new("codex", codex_decision))
}

/// Split Codex launch arguments for `codex app-server` and `codex --remote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerArgs {
    pub server: Vec<String>,
    pub tui: Vec<String>,
}

fn split_long_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some(eq) = arg.find('=') {
            return (&arg[..eq], Some(&arg[(eq + 1)..]));
        }
    }
    (arg, None)
}

/// Splits Codex launch arguments into server flags and TUI flags, or returns `None`
/// for unknown flags, subcommands, or missing flag values.
#[must_use]
pub fn server_args(args: &[String]) -> Option<ServerArgs> {
    let mut server = Vec::new();
    let mut at = 0usize;
    while at < args.len() {
        let arg = &args[at];
        if arg == "--" {
            break;
        }
        let (flag, inline) = split_long_flag(arg);
        let is_shared = SHARED_FLAGS.contains(&flag);
        let is_tui = TUI_FLAGS.contains(&flag);
        if !is_shared && !is_tui {
            return None;
        }
        let value = match inline {
            Some(v) => v,
            None => {
                at += 1;
                args.get(at)?.as_str()
            }
        };
        if is_shared {
            server.push(flag.to_owned());
            server.push(value.to_owned());
        }
        at += 1;
    }
    Some(ServerArgs {
        server,
        tui: args.to_vec(),
    })
}

/// Builds `["codex", "resume", ...kept_flags, thread_lowercase]` from a running Codex TUI's `argv`
/// and UUID `thread`, or returns `None` if `argv` is not a recognized Codex invocation or contains
/// unknown flags/subcommands.
#[must_use]
pub fn codex_resume_argv(argv: &[String], thread: &str) -> Option<Vec<String>> {
    let at = codex_args_at(argv)?;
    if !thread_id_re().is_some_and(|re| re.is_match(thread)) {
        return None;
    }
    let resumed = argv.get(at).map(String::as_str) == Some("resume");
    let slice_start = if resumed { at + 1 } else { at };
    let args = argv.get(slice_start..).unwrap_or(&[]);
    let mut kept = Vec::new();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if resumed && (!arg.starts_with('-') || RESUME_PICKS.contains(&arg.as_str())) {
            index += 1;
            continue;
        }
        let (flag, inline) = split_long_flag(arg);
        if flag == "--remote" {
            if inline.is_none() {
                index += 1;
            }
            index += 1;
            continue;
        }
        if !SHARED_FLAGS.contains(&flag) && !TUI_FLAGS.contains(&flag) {
            return None;
        }
        let value = match inline {
            Some(v) => v,
            None => {
                index += 1;
                args.get(index)?.as_str()
            }
        };
        kept.push(flag.to_owned());
        kept.push(value.to_owned());
        index += 1;
    }
    let mut out = Vec::with_capacity(kept.len() + 3);
    out.push("codex".to_owned());
    out.push("resume".to_owned());
    out.extend(kept);
    out.push(thread.to_ascii_lowercase());
    Some(out)
}

fn posix_words(args: &[String]) -> Result<String, CodexApprovalsError> {
    let Some((first, rest)) = args.split_first() else {
        return Ok(String::new());
    };
    let rest_refs: Vec<&str> = rest.iter().map(String::as_str).collect();
    let rendered = shell_command_line(PaneShell::Posix, first, &rest_refs)
        .map_err(|e| CodexApprovalsError::ShellQuote(e.to_string()))?;
    Ok(format!(" {rendered}"))
}

/// Renders the POSIX launcher script that starts `codex app-server` on a private Unix socket,
/// waits up to 8s for the socket, and launches `codex --remote` (falling back to plain `codex`).
pub fn launcher_script(
    dir: &str,
    server: &[String],
    tui: &[String],
    plain: &[String],
) -> Result<String, CodexApprovalsError> {
    let dir_quoted = shell_command_line(PaneShell::Posix, dir, &[])
        .map_err(|e| CodexApprovalsError::ShellQuote(e.to_string()))?;
    let mut app_server_args = Vec::with_capacity(server.len() + 1);
    app_server_args.push("app-server".to_owned());
    app_server_args.extend(server.iter().cloned());

    let server_words = posix_words(&app_server_args)?;
    let plain_words = posix_words(plain)?;
    let tui_words = posix_words(tui)?;

    let lines = [
        "#!/bin/sh".to_owned(),
        "# Written by Ovis for one Codex launch (server/approvals/codex.ts); removed with its folder when Codex ends.".to_owned(),
        format!("dir={dir_quoted}"),
        format!("socket=\"$dir/{SOCKET_NAME}\""),
        "server=".to_owned(),
        "stop() { if [ -n \"$server\" ]; then kill \"$server\" 2>/dev/null; server=; fi; rm -rf \"$dir\"; }".to_owned(),
        "trap stop EXIT".to_owned(),
        "trap 'stop; exit 129' HUP".to_owned(),
        "trap 'stop; exit 143' TERM".to_owned(),
        "set -m".to_owned(),
        format!("codex{server_words} --listen \"unix://$socket\" </dev/null >/dev/null 2>&1 &"),
        "server=$!".to_owned(),
        "tries=0".to_owned(),
        "while [ ! -S \"$socket\" ] && kill -0 \"$server\" 2>/dev/null && [ \"$tries\" -lt 160 ]; do sleep 0.05; tries=$((tries + 1)); done".to_owned(),
        "if [ ! -S \"$socket\" ]; then".to_owned(),
        "  stop".to_owned(),
        "  trap - EXIT HUP TERM".to_owned(),
        format!("  exec codex{plain_words}"),
        "fi".to_owned(),
        format!("codex --remote \"unix://$socket\"{tui_words}"),
        String::new(),
    ];
    Ok(lines.join("\n"))
}
